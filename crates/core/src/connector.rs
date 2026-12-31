//! What a connector's tool does: reads, or writes to the service it is
//! connected to. One classifier for Desk's connector gate, the connector
//! binding and the policy engine's `@connector_write`.

/// Every built-in adapter's `tool_prefix`.
pub const ADAPTERS: &[&str] = &[
    "github",
    "google",
    "linear",
    "jira",
    "datadog",
    "cloudflare",
    "grafana",
    "bank",
    "metabase",
    "xero",
    "spotify",
    "freeagent",
    "postmark",
    "sendgrid",
    "elevenlabs",
    "fish_audio",
    "seedance",
    "seedream",
    "hubspot",
    "notion",
    "browser",
    "obscura",
    "email",
    "slack",
];

/// The adapters that browse rather than change a connected service.
const BROWSING: &[&str] = &["browser", "obscura"];

/// An adapter's tools that set up its connection, or keep the agent's own
/// state, on the hub: never a change in the service itself.
const OWN: &[&str] = &[
    "email.setup",
    "email.sort_rule_save",
    "freeagent.setup",
    "github.clone",
    "google.setup",
    "slack.app_configure",
    "slack.app_scaffold",
    "slack.connect",
    "slack.disconnect",
    "slack.draft",
    "slack.user_token_clear",
    "slack.user_token_set",
    "spotify.setup",
];

/// Whether `name` is a connected service's adapter: one that doesn't
/// browse.
pub fn is_connector(name: &str) -> bool {
    ADAPTERS.contains(&name) && !BROWSING.contains(&name)
}

/// Every connected service's adapter ([`is_connector`]).
pub fn connectors() -> impl Iterator<Item = &'static str> {
    ADAPTERS.iter().copied().filter(|name| is_connector(name))
}

/// The namespace `tool` (`linear.issue_create`) is in: the part before its
/// first dot, or the whole name when it has none.
pub fn prefix(tool: &str) -> &str {
    tool.split_once('.').map_or(tool, |(prefix, _)| prefix)
}

/// Whether `tool` acts on a connected service: an adapter's tool other
/// than a browser's or one that sets the agent up ([`OWN`]).
pub fn reaches_a_service(tool: &str) -> bool {
    tool.split_once('.')
        .is_some_and(|(prefix, _)| is_connector(prefix))
        && !OWN.contains(&tool)
}

/// Whether a call of `tool` writes to a connected service
/// ([`reaches_a_service`]): as the call `said` when it said, else as its
/// name reads ([`is_read`]).
pub fn writes(tool: &str, said: Option<bool>) -> bool {
    reaches_a_service(tool) && said.unwrap_or_else(|| !is_read(tool))
}

/// Words that name a change.
const WRITES: &[&str] = &[
    "add",
    "append",
    "archive",
    "assign",
    "bulk",
    "cancel",
    "clear",
    "clone",
    "configure",
    "confirm",
    "connect",
    "copy",
    "create",
    "delete",
    "disconnect",
    "draft",
    "edit",
    "forward",
    "invite",
    "kick",
    "link",
    "mark",
    "merge",
    "move",
    "mute",
    "native",
    "pin",
    "post",
    "purge",
    "react",
    "remove",
    "rename",
    "reply",
    "rerun",
    "reset",
    "restore",
    "revert",
    "review",
    "scaffold",
    "send",
    "set",
    "setup",
    "share",
    "transition",
    "unarchive",
    "undo",
    "unmute",
    "unpin",
    "update",
    "upload",
    "wipe",
    "write",
];

/// Words that name only a read.
const READS: &[&str] = &[
    "accounts",
    "aggregate",
    "children",
    "compare",
    "contacts",
    "current",
    "diff",
    "export",
    "fields",
    "find",
    "folders",
    "get",
    "history",
    "inbox",
    "info",
    "items",
    "list",
    "logs",
    "lookup",
    "members",
    "metadata",
    "query",
    "read",
    "runs",
    "scalar",
    "search",
    "status",
    "tables",
    "view",
];

/// Tools whose words say otherwise of them: `status` names a read in
/// `github.ci_status` but sets a board column in `github.project_item_status`.
const NAMED: &[(&str, bool)] = &[
    ("github.viewer", true),
    ("github.workspaces", true),
    ("jira.workspaces", true),
    ("linear.workspaces", true),
    ("github.issues_changed", true),
    ("github.repo_labels", true),
    ("github.project_item_status", false),
    ("github.issue_labels", false),
    ("bank.workspaces", true),
    ("slack.workspaces", true),
    ("slack.thread", true),
    ("bank.balances", true),
    ("bank.transactions", true),
    ("cloudflare.token_verify", true),
    ("cloudflare.security_events", true),
    ("grafana.log_patterns", true),
    ("linear.viewer", true),
    ("linear.upload_read", true),
    ("jira.myself", true),
    ("jira.board_order", true),
    ("google.workspaces", true),
    ("google.calendar.calendars", true),
    ("google.calendar.events", true),
    ("google.calendar.freebusy", true),
    ("google.calendar.colors", true),
    ("google.drive.ls", true),
    ("google.drive.download", true),
    ("google.drive.permissions", true),
    ("google.drive.drives", true),
    ("google.docs.cat", true),
    ("google.docs.find_replace", false),
    ("google.gmail.attachment", true),
    ("google.gmail.draft_get", true),
    ("google.tasks.lists", true),
    ("google.people.me", true),
    ("freeagent.workspaces", true),
    ("freeagent.company", true),
    ("freeagent.profit_and_loss_summary", true),
    ("freeagent.journal_set_get", true),
    ("email.unsubscribe_lists", true),
    ("elevenlabs.workspaces", true),
    ("elevenlabs.models", true),
    ("elevenlabs.voices", true),
    ("fish_audio.workspaces", true),
    ("fish_audio.models", true),
    ("fish_audio.voices", true),
    ("seedance.workspaces", true),
    ("seedance.models", true),
    ("seedance.status", true),
    ("seedream.workspaces", true),
    ("seedream.models", true),
];

/// Whether connector `tool` only reads. Its name after the connector, split
/// into words (`gmail.search`, `issue_list`): a read names a read word and
/// no change; anything else, a generic `api` passthrough included, is a
/// write.
pub fn is_read(tool: &str) -> bool {
    let Some((_, action)) = tool.split_once('.') else {
        return false;
    };
    if let Some((_, read)) = NAMED.iter().find(|(name, _)| *name == tool) {
        return *read;
    }
    reads_by_words(action.split(['.', '_']))
}

/// [`is_read`] for any tool, a connector's or an MCP server's
/// (`stripe_list_refunds`): a name with no connector before a dot is read
/// by its words alone.
pub fn reads_only(tool: &str) -> bool {
    match tool.contains('.') {
        true => is_read(tool),
        false => reads_by_words(tool.split(['_', '-'])),
    }
}

/// Whether `words` name a read and no change.
fn reads_by_words<'a>(words: impl Iterator<Item = &'a str>) -> bool {
    let words: Vec<&str> = words.collect();
    words.iter().any(|w| READS.contains(w))
        && !words.iter().any(|w| WRITES.contains(w) || *w == "api")
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connected_service_is_written_to_by_its_writes_alone() {
        for tool in [
            "linear.issue_create",
            "freeagent.invoice_create",
            "slack.post_message",
            "email.send",
            "hubspot.contact_update",
            "github.api",
            "google.gmail.send",
        ] {
            assert!(writes(tool, None), "{tool}");
        }
        for tool in [
            "linear.issue_get",
            "jira.search",
            "slack.history",
            "browser.click",
            "obscura.fetch",
            "slack.connect",
            "slack.draft",
            "google.setup",
            "email.sort_rule_save",
            "github.clone",
            "connections.connect",
            "vault.set",
            "mcp.install",
            "messaging.send",
            "nameless",
        ] {
            assert!(!writes(tool, None), "{tool}");
        }
    }

    #[test]
    fn a_connector_is_an_adapter_that_does_not_browse() {
        assert!(is_connector("freeagent") && is_connector("email"));
        assert!(!is_connector("browser") && !is_connector("obscura") && !is_connector("vault"));
        assert_eq!(connectors().count(), ADAPTERS.len() - BROWSING.len());
    }

    #[test]
    fn a_calls_own_word_outranks_its_name() {
        assert!(!writes("freeagent.api", Some(false)));
        assert!(writes("linear.issue_get", Some(true)));
        assert!(!writes("browser.click", Some(true)));
        assert!(!writes("vault.set", Some(true)));
    }

    #[test]
    fn reads_and_writes_are_told_apart_and_what_is_unclear_is_a_write() {
        for read in [
            "linear.issue_get",
            "linear.comment_list",
            "linear.issue_history",
            "github.pr_diff",
            "github.workflow_run_logs",
            "github.viewer",
            "github.workspaces",
            "jira.workspaces",
            "linear.workspaces",
            "github.projects_list",
            "github.project_get",
            "github.project_items",
            "github.issues_changed",
            "github.repo_labels",
            "google.gmail.search",
            "google.chat.messages_list",
            "email.inbox",
            "email.unsubscribe_lists",
            "slack.read",
            "slack.lookup_user_by_email",
            "slack.workspaces",
            "slack.search",
            "slack.thread",
            "datadog.logs_search",
            "metabase.card_query",
            "bank.workspaces",
            "bank.accounts",
            "bank.balances",
            "bank.transactions",
            "cloudflare.token_verify",
            "cloudflare.accounts_list",
            "cloudflare.zones_list",
            "cloudflare.analytics_query",
            "cloudflare.security_events",
            "grafana.datasources_list",
            "grafana.loki_query",
            "grafana.loki_labels_list",
            "grafana.loki_export",
            "grafana.prometheus_query",
            "grafana.prometheus_series_list",
            "grafana.prometheus_labels_list",
            "grafana.tempo_search",
            "grafana.tempo_trace_get",
            "grafana.alert_rules_list",
            "grafana.alerts_list",
            "grafana.log_patterns",
            "grafana.dashboards_search",
            "grafana.dashboard_get",
            "grafana.annotations_list",
            "elevenlabs.models",
            "fish_audio.voices",
        ] {
            assert!(is_read(read), "{read} reads");
        }
        for write in [
            "linear.issue_create",
            "notes.history_purge",
            "notes.history_reset",
            "notes.history_restore",
            "notes.history_revert",
            "notes.history_undo",
            "notes.history_wipe",
            "linear.issue_bulk_update",
            "github.pr_merge",
            "github.pr_comment",
            "github.api",
            "grafana.api",
            "github.branch_protection",
            "github.project_item_status",
            "github.project_item_move",
            "github.project_item_add",
            "github.issue_labels",
            "google.gmail.send",
            "google.gmail.draft_send",
            "email.send",
            "email.rules",
            "email.unsubscribe",
            "slack.post_message",
            "slack.send",
            "slack.react",
            "datadog.monitors_mute",
            "metabase.dataset_query_native",
            "jira.transition_issue",
            // They spend the account's money.
            "elevenlabs.speech",
            "elevenlabs.sound_effect",
            "elevenlabs.music",
            "fish_audio.speech",
            "seedance.video",
            "seedream.image",
            "nameless",
        ] {
            assert!(!is_read(write), "{write} writes");
        }
    }

    #[test]
    fn an_mcp_tool_with_no_connector_is_read_by_its_words() {
        for read in [
            "stripe_list_refunds",
            "xero-get-payments",
            "linear.issue_list",
        ] {
            assert!(reads_only(read), "{read} reads");
        }
        for write in [
            "stripe_create_refund",
            "xero_payments_api",
            "nameless",
            "xero.payment_create",
        ] {
            assert!(!reads_only(write), "{write} writes");
        }
    }
}
