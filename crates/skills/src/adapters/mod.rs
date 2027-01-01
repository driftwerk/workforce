#[cfg(feature = "github")]
pub mod github;

#[cfg(feature = "google")]
pub mod google;

#[cfg(feature = "linear")]
pub mod linear;

#[cfg(feature = "jira")]
pub mod jira;

#[cfg(feature = "datadog")]
pub mod datadog;

#[cfg(feature = "cloudflare")]
pub mod cloudflare;

#[cfg(feature = "grafana")]
pub mod grafana;

#[cfg(feature = "bank")]
pub mod bank;

#[cfg(feature = "metabase")]
pub mod metabase;

#[cfg(feature = "hubspot")]
pub mod hubspot;

#[cfg(feature = "notion")]
pub mod notion;

#[cfg(feature = "slack")]
pub mod slack;

#[cfg(feature = "teams")]
pub mod teams;

#[cfg(feature = "browser")]
pub mod browser;

/// The headless browser a server hub runs (Chromium over the DevTools
/// Protocol, one profile per agent and person): what `browser.*` is on a hub
/// without Desk. A Desk hub uses the person's own Chrome instead
/// ([`browser`]).
#[cfg(feature = "browser")]
pub mod browser_headless;

#[cfg(feature = "obscura")]
pub mod obscura;

#[cfg(feature = "email")]
pub mod email;

#[cfg(any(feature = "email", feature = "google"))]
pub mod outbound_mail;

#[cfg(feature = "postmark")]
pub mod postmark;

#[cfg(any(feature = "seedance", feature = "seedream"))]
mod model_ark;
#[cfg(feature = "seedance")]
pub mod seedance;
#[cfg(feature = "seedream")]
pub mod seedream;
#[cfg(feature = "sendgrid")]
pub mod sendgrid;

#[cfg(feature = "media")]
pub mod media;

#[cfg(feature = "elevenlabs")]
pub mod elevenlabs;

#[cfg(feature = "fish_audio")]
pub mod fish_audio;

#[cfg(feature = "xero")]
pub mod xero;

#[cfg(feature = "freeagent")]
pub mod freeagent;

#[cfg(feature = "spotify")]
pub mod spotify;

// `messaging` and `messaging_routing` depend on `tokio::sync::RwLock`, which
// is only linked when at least one adapter feature brings tokio in. Gate the
// modules to match so the crate still builds with `default = []`.
#[cfg(any(
    feature = "slack",
    feature = "teams",
    feature = "github",
    feature = "google",
    feature = "linear",
    feature = "jira",
    feature = "datadog",
    feature = "cloudflare",
    feature = "grafana",
    feature = "metabase",
    feature = "hubspot",
    feature = "notion",
    feature = "browser",
    feature = "obscura",
    feature = "email",
    feature = "postmark",
    feature = "sendgrid",
    feature = "xero",
    feature = "freeagent",
    feature = "media",
))]
pub mod messaging;

#[cfg(any(
    feature = "slack",
    feature = "teams",
    feature = "github",
    feature = "google",
    feature = "linear",
    feature = "jira",
    feature = "datadog",
    feature = "cloudflare",
    feature = "grafana",
    feature = "metabase",
    feature = "hubspot",
    feature = "notion",
    feature = "browser",
    feature = "obscura",
    feature = "email",
    feature = "postmark",
    feature = "sendgrid",
    feature = "xero",
    feature = "freeagent",
    feature = "media",
))]
pub mod messaging_routing;

pub mod utils;

pub mod time;

#[cfg(any(feature = "metabase", feature = "grafana"))]
pub mod access;

#[cfg(any(feature = "datadog", feature = "grafana"))]
pub mod pacer;

#[cfg(any(feature = "datadog", feature = "grafana"))]
pub mod export;

#[cfg(any(feature = "jira", feature = "linear"))]
pub mod file_read;

pub mod auth;

/// The `[[vault:<key>]]` resolver, which lives in `workforce_agent` so the
/// core `http.*` tools can share it. Re-exported here under its original path
/// for the browser and obscura adapters.
#[cfg(any(feature = "browser", feature = "obscura"))]
pub mod credential_resolver {
    pub use workforce_agent::security::vault_refs::*;
}

#[cfg(feature = "slack")]
pub mod image_view;

#[cfg(feature = "slack")]
pub mod user_photo;

#[cfg(test)]
pub(crate) mod test_support;

/// The connectors that make media: everything the hub needs of one is in
/// its [`media::tools::Connector`].
#[cfg(feature = "media")]
pub fn media_connectors() -> impl Iterator<Item = &'static media::tools::Connector> {
    const ALL: &[&media::tools::Connector] = &[
        #[cfg(feature = "elevenlabs")]
        &elevenlabs::CONNECTOR,
        #[cfg(feature = "fish_audio")]
        &fish_audio::CONNECTOR,
        #[cfg(feature = "seedance")]
        &seedance::CONNECTOR,
        #[cfg(feature = "seedream")]
        &seedream::CONNECTOR,
    ];
    ALL.iter().copied()
}

/// The media connector `id` names.
#[cfg(feature = "media")]
pub fn media_connector(id: &str) -> Option<&'static media::tools::Connector> {
    media_connectors().find(|c| c.service.id == id)
}

/// Every compiled-in service adapter's definition: its tools and the
/// policies it suggests for them.
pub fn definitions() -> Vec<crate::definition::SkillDefinition> {
    const ALL: &[fn() -> crate::definition::SkillDefinition] = &[
        #[cfg(feature = "github")]
        github::GithubSkill::definition,
        #[cfg(feature = "linear")]
        linear::LinearSkill::definition,
        #[cfg(feature = "jira")]
        jira::JiraSkill::definition,
        #[cfg(feature = "datadog")]
        datadog::DatadogSkill::definition,
        #[cfg(feature = "metabase")]
        metabase::MetabaseSkill::definition,
        #[cfg(feature = "hubspot")]
        hubspot::HubspotSkill::definition,
        #[cfg(feature = "notion")]
        notion::NotionSkill::definition,
        #[cfg(feature = "slack")]
        slack::SlackSkill::definition,
        #[cfg(feature = "browser")]
        browser_headless::BrowserSkill::definition,
        #[cfg(feature = "obscura")]
        obscura::ObscuraSkill::definition,
        #[cfg(feature = "email")]
        email::EmailSkill::definition,
        #[cfg(feature = "postmark")]
        postmark::PostmarkSkill::definition,
        #[cfg(feature = "seedance")]
        seedance::definition,
        #[cfg(feature = "seedream")]
        seedream::definition,
        #[cfg(feature = "sendgrid")]
        sendgrid::SendGridSkill::definition,
        #[cfg(feature = "elevenlabs")]
        elevenlabs::definition,
        #[cfg(feature = "fish_audio")]
        fish_audio::definition,
        #[cfg(feature = "xero")]
        xero::XeroSkill::definition,
        #[cfg(feature = "freeagent")]
        freeagent::FreeAgentSkill::definition,
        #[cfg(feature = "spotify")]
        spotify::SpotifySkill::definition,
    ];
    ALL.iter().map(|definition| definition()).collect()
}

/// Read-only tool names across every compiled-in service adapter.
///
/// This is adapter knowledge — "which of my tools never mutate" — and the
/// single source for callers that grant a restricted, non-mutating subset
/// (e.g. research-worker sub-agents). It does not decide which of these an
/// autonomous caller should actually receive; that judgement lives with the
/// caller (see the hub's worker allowlist).
pub fn read_only_adapter_tools() -> Vec<&'static str> {
    let mut tools: Vec<&'static str> = Vec::new();
    #[cfg(feature = "datadog")]
    tools.extend_from_slice(datadog::READ_TOOLS);
    #[cfg(feature = "cloudflare")]
    tools.extend_from_slice(cloudflare::READ_TOOLS);
    #[cfg(feature = "grafana")]
    tools.extend_from_slice(grafana::READ_TOOLS);
    #[cfg(feature = "jira")]
    tools.extend_from_slice(jira::READ_TOOLS);
    #[cfg(feature = "linear")]
    tools.extend(linear::read_tools());
    #[cfg(feature = "metabase")]
    tools.extend_from_slice(metabase::READ_TOOLS);
    #[cfg(feature = "postmark")]
    tools.extend_from_slice(postmark::READ_TOOLS);
    #[cfg(feature = "sendgrid")]
    tools.extend_from_slice(sendgrid::READ_TOOLS);
    tools
}

/// Every compiled-in adapter tool that only reads, the person's own
/// connectors (bank, email) included: what a Library feed may refresh from
/// with no one there.
pub fn feed_read_tools() -> Vec<&'static str> {
    let mut tools = read_only_adapter_tools();
    #[cfg(feature = "bank")]
    tools.extend_from_slice(bank::READ_TOOLS);
    #[cfg(feature = "email")]
    tools.extend_from_slice(email::READ_TOOLS);
    #[cfg(feature = "github")]
    tools.extend_from_slice(github::READ_TOOLS);
    #[cfg(feature = "notion")]
    tools.extend_from_slice(notion::READ_TOOLS);
    tools
}

/// The tools whose results are what other people wrote in a connected
/// system (an issue, a comment, a page, a ticket, an alert): outside content
/// as it is, fenced or not, so a turn that reads it is guarded against it
/// ([`workforce_agent::security::monitor::Knowledge::outside_reads`]). Each
/// only reads.
pub fn outside_reads() -> Vec<String> {
    let mut tools: Vec<&'static str> = Vec::new();
    #[cfg(feature = "datadog")]
    tools.extend_from_slice(datadog::READ_TOOLS);
    #[cfg(feature = "cloudflare")]
    tools.extend_from_slice(cloudflare::OUTSIDE_READS);
    #[cfg(feature = "grafana")]
    tools.extend_from_slice(grafana::OUTSIDE_READS);
    #[cfg(feature = "jira")]
    tools.extend_from_slice(jira::READ_TOOLS);
    #[cfg(feature = "linear")]
    tools.extend(linear::read_tools());
    #[cfg(feature = "metabase")]
    tools.extend_from_slice(metabase::READ_TOOLS);
    #[cfg(feature = "notion")]
    tools.extend_from_slice(notion::READ_TOOLS);
    #[cfg(feature = "github")]
    tools.extend_from_slice(github::READ_TOOLS);
    // Voices other people published, by the names they gave them.
    #[cfg(feature = "elevenlabs")]
    tools.push("elevenlabs.voices");
    #[cfg(feature = "fish_audio")]
    tools.push("fish_audio.voices");
    #[cfg(feature = "hubspot")]
    tools.extend(
        hubspot::HubspotSkill::tool_names()
            .into_iter()
            .filter(|tool| workforce_common::connector_binding::is_read(tool)),
    );
    tools.into_iter().map(str::to_string).collect()
}

#[cfg(all(
    test,
    feature = "datadog",
    feature = "jira",
    feature = "linear",
    feature = "metabase"
))]
mod read_only_adapter_tools_tests {
    use super::read_only_adapter_tools;

    #[test]
    fn includes_reads_and_excludes_writes() {
        let reads = read_only_adapter_tools();
        for name in [
            "datadog.logs_search",
            "datadog.logs_export",
            "jira.search",
            "linear.issue_search",
            "metabase.card_query",
        ] {
            assert!(reads.contains(&name), "{name} should be read-only");
        }
        for name in [
            "datadog.monitors_create",
            "datadog.api",
            "jira.create_issue",
            "jira.api",
            "linear.issue_create",
            "metabase.card_create",
        ] {
            assert!(!reads.contains(&name), "{name} must not be read-only");
        }
    }
}

#[cfg(all(test, feature = "cloudflare"))]
mod cloudflare_reads_tests {
    #[test]
    fn cloudflare_reads_are_worker_safe_and_analytics_and_security_are_outside_content() {
        let reads = super::read_only_adapter_tools();
        assert!(super::cloudflare::READ_TOOLS
            .iter()
            .all(|tool| reads.contains(tool)));
        let outside = super::outside_reads();
        assert!(outside.iter().any(|t| t == "cloudflare.analytics_query"));
        assert!(outside.iter().any(|t| t == "cloudflare.security_events"));
        assert!(!outside.iter().any(|t| t == "cloudflare.zones_list"));
    }
}

#[cfg(all(test, feature = "grafana"))]
mod grafana_reads_tests {
    #[test]
    fn grafana_reads_are_worker_safe_and_all_but_the_datasource_list_are_outside_content() {
        let reads = super::read_only_adapter_tools();
        assert!(super::grafana::READ_TOOLS
            .iter()
            .all(|tool| reads.contains(tool)));
        assert!(!reads.contains(&"grafana.api"));
        let outside = super::outside_reads();
        for tool in super::grafana::READ_TOOLS {
            assert_eq!(
                outside.iter().any(|t| t == tool),
                *tool != "grafana.datasources_list",
                "{tool}"
            );
        }
    }
}

#[cfg(all(test, feature = "linear", feature = "hubspot", feature = "github"))]
mod outside_reads_tests {
    #[test]
    fn a_connectors_reads_are_outside_content_and_its_writes_are_not() {
        let reads = super::outside_reads();
        for read in [
            "linear.issue_get",
            "linear.comment_list",
            "github.list_issues",
            "hubspot.ticket_get",
        ] {
            assert!(reads.iter().any(|t| t == read), "{read}");
        }
        for write in ["linear.issue_create", "linear.comment_add", "hubspot.api"] {
            assert!(!reads.iter().any(|t| t == write), "{write}");
        }
    }
}
