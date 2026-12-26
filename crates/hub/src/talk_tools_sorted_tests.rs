//! Every tool is sorted: left off a talk (`workforce_agent::talk`), or named
//! here as one it may call. A tool added since fails here until it is sorted,
//! so none that starts work of its own, or changes the agent, is reached from
//! a talk because nobody thought of it. What the lists miss, whatever starts
//! or schedules work still refuses (`talk::lasting_refusal`).

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

use crate::source_scan::{code, crates, sources};
use workforce_agent::talk::offered;
use workforce_agent::tools::dispatch::surface_effect_of;
use workforce_agent::tools::SurfaceEffect;

/// The tools a talk may call, each within a member's powers and refused where
/// it would ask: they read, make something in the turn itself, or act on an
/// outside service as the person ([`OUTSIDE`]). Each is named by itself, so a
/// new one is sorted too, whatever family it joins.
const ALLOWED: &[&str] = &[
    // Outside services, as the person's own connection lets them.
    "atlassian",
    "calendar.create_event",
    "calendar.delete_event",
    "calendar.events",
    "calendar.free_time",
    "calendar.list",
    "calendar.show",
    "calendar.update_event",
    "database.columns",
    "database.explain",
    "database.export",
    "database.list_instances",
    "database.query",
    "database.schemas",
    "database.tables",
    "email.accounts",
    "email.archive",
    "email.contacts",
    "email.delete",
    "email.draft",
    "email.folder_create",
    "email.folder_delete",
    "email.folder_rename",
    "email.folders",
    "email.get_attachment",
    "email.inbox",
    "email.mark",
    "email.move",
    "email.read",
    "email.search",
    "email.sort_rules",
    "email.undo",
    "email.unsubscribe_lists",
    "freeagent",
    "get_user_photo",
    "google",
    "hubspot",
    "linear",
    "messaging.channel_info",
    "messaging.emoji_list",
    "messaging.get_mode",
    "messaging.list_modes",
    "messaging.list_pins",
    "messaging.member_info",
    "messaging.read",
    "messaging.read_thread",
    "messaging.send",
    "messaging.whoami",
    "posthog",
    "slack.app_scaffold",
    "slack.channel_info",
    "slack.get_message_replies",
    "slack.list_channel_members",
    "slack.list_channels",
    "slack.list_files",
    "slack.list_user_conversations",
    "slack.list_users",
    "slack.lookup_user_by_email",
    "slack.read",
    "slack.search_messages",
    "slack.status",
    "slack.user_info",
    "spotify",
    // What the agent knows and its own standing, read.
    "budget",
    "compaction",
    "context.drop",
    "context.fuse",
    "context.status",
    "context.suggest",
    "costs.analyze",
    "costs.forecast",
    "help",
    "identity.jira_user_by_my_email",
    "identity.jira_users_named",
    "identity.lifecycle",
    "identity.linear_member_by_my_email",
    "identity.linear_members_named",
    "identity.whoami",
    "know_how",
    "knowledge.ask",
    "knowledge.explain",
    "knowledge.graph",
    "knowledge.impact",
    "knowledge.overview",
    "knowledge.status",
    "knowledge.symbol",
    "mcp.list",
    "mcp.list_presets",
    "mcp.list_remote_tools",
    "mcp.show",
    "mcp.workspace_list",
    "memory",
    "pricing.list",
    "read_source.list",
    "security.audit",
    "sentinel.history",
    "sentinel.scan",
    "sentinel.status",
    "settings",
    "stats.cache_status",
    "stats.compare_models",
    "stats.efficiency_report",
    "stats.my_usage",
    "stats.outlier_analysis",
    "stats.routing_history",
    "stats.task_history",
    "stats.ticket_cost",
    "stats.tool_costs",
    "training_citations",
    // Work done within the turn. Those that run commands need a power no talk
    // has (`Capability::ShellExec`).
    "artifact",
    "chart",
    "code.build",
    "code.cargo",
    "code.context",
    "code.diff",
    "code.find",
    "code.git",
    "code.lint",
    "code.read",
    "code.search",
    "code.symbols",
    "code.test",
    "code.tree",
    "compose_video",
    "data.inspect",
    "data.query",
    "decide.ask",
    "diagram",
    "exec.run",
    "export_csv",
    "export_report",
    "export_xlsx",
    "filesystem.glob",
    "filesystem.grep",
    "filesystem.list",
    "filesystem.read",
    "generate_report",
    "repo.glob",
    "repo.grep",
    "repo.list",
    "repo.read",
    "report_findings",
    "time.sleep",
    "tool.retrieve",
    "trim_video",
    "video_to_gif",
    "view_attachment",
    // A coding session's own tools, never a turn's.
    "Bash",
    "Edit",
    "Glob",
    "Grep",
    "Read",
    "Write",
    // Setting, event and secret names, and test tools beside the runner.
    "catalogue.remove_entry",
    "counting_tool",
    "desk_boss.revoke",
    "desk_knows.revoke",
    "edit",
    "late_registering",
    "ledger.add",
    "auth.test",
    "email.incoming",
    "email.label_changed",
    "llm.interactive_max_rounds",
    "llm.max_rounds",
    "sheets.append",
    "slack.bot_token",
    "slack.com",
    "slack.mention",
    "slack.message",
    "slack.reaction",
];

/// The tools of outside services a talk may call: `<service> <kind>: <tools>`.
const OUTSIDE: &str = include_str!("talk_tools_outside.txt");

/// The names [`OUTSIDE`] gives.
fn outside() -> BTreeSet<String> {
    OUTSIDE
        .lines()
        .filter(|line| !line.starts_with('#'))
        .flat_map(|line| {
            let (head, tools) = line.split_once(": ").expect("`<service> <kind>: <tools>`");
            let service = head.split(' ').next().unwrap();
            tools
                .split(' ')
                .map(move |tool| format!("{service}.{tool}"))
        })
        .collect()
}

/// The names of `family.tool` in `source`, for the `families` whose tools
/// are made from specs that no pattern of [`named`]'s finds.
fn of_families(source: &str, families: &BTreeSet<String>) -> Vec<String> {
    static DOTTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""([a-z][a-z0-9_]*)((?:\.[a-z][a-z0-9_]*)+)""#).unwrap());
    DOTTED
        .captures_iter(source)
        .filter(|c| families.contains(&c[1]))
        .map(|c| format!("{}{}", &c[1], &c[2]))
        .collect()
}

/// The tool names `source` gives: a tool's `name`, literal or by a constant
/// beside it, and those of the tables tools are made from.
fn named(source: &str) -> Vec<String> {
    static CONST: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"const (\w+): &(?:'static )?str\s*=\s*"([^"]+)""#).unwrap());
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"fn name\(&self\)\s*->\s*&(?:'static )?str\s*\{\s*("?)([\w.:]+)"?\s*\}"#)
            .unwrap()
    });
    static TABLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?:name: |=> |name = )"([a-z][a-z_0-9]*\.[a-z][a-z_0-9]*)""#).unwrap()
    });
    let constant = |name: &str| {
        CONST
            .captures_iter(source)
            .find(|c| &c[1] == name)
            .map(|c| c[2].to_string())
    };
    NAME.captures_iter(source)
        .filter_map(|c| match &c[1] {
            "" => constant(c[2].rsplit("::").next()?),
            _ => Some(c[2].to_string()),
        })
        .chain(TABLE.captures_iter(source).map(|c| c[1].to_string()))
        .collect()
}

#[tokio::test]
async fn every_tool_is_left_off_a_talk_or_named_as_one_it_may_call() {
    let crates = crates();
    let written = |dirs: &[&str]| -> Vec<String> {
        dirs.iter()
            .flat_map(|dir| sources(&crates.join(dir)))
            .filter(|path| path.extension().is_some_and(|e| e == "rs"))
            .filter(|path| {
                let name = path.strip_prefix(&crates).unwrap();
                !name.to_string_lossy().contains("test")
            })
            .map(|path| code(&std::fs::read_to_string(path).unwrap()))
            .collect()
    };
    let families: BTreeSet<String> = std::fs::read_dir(crates.join("skills/src/adapters"))
        .unwrap()
        .filter_map(|entry| Some(entry.unwrap().path().file_stem()?.to_str()?.to_string()))
        .collect();
    let tmp = tempfile::tempdir().unwrap();
    let service = crate::serve::testing::plain_service(tmp.path()).await;
    let mut all: BTreeSet<String> = written(&["agent-runtime/src", "hub/src", "skills/src"])
        .iter()
        .flat_map(|source| named(source))
        .chain(service.tools.names())
        .collect();
    // A field of a tool's answer is `<service>.<tool>.<field>`, and no tool.
    // A service's own name is none either: some give it as their name.
    let of_specs: Vec<String> = written(&["skills/src"])
        .iter()
        .flat_map(|source| of_families(source, &families))
        .filter(|name| {
            let (of, _) = name.rsplit_once('.').unwrap();
            !(of.contains('.') && all.contains(of))
        })
        .collect();
    all.extend(of_specs);
    assert!(all.len() > 600, "the scan finds the tools: {}", all.len());
    for known in [
        "notify",
        "vault.get",
        "memory",
        "jira.search",
        "google.gmail.send",
        "freeagent.invoice_send_email",
        "linear.project_create",
    ] {
        assert!(all.contains(known), "{known} is found");
    }
    let outside = outside();
    let unsorted: Vec<&String> = all
        .iter()
        .filter(|tool| {
            offered(tool) && !ALLOWED.contains(&tool.as_str()) && !outside.contains(*tool)
        })
        .collect();
    assert!(
        unsorted.is_empty(),
        "may a talk with another hub's agent call these? If one starts work that carries on, \
         changes the agent, or reaches what is secret or another conversation, add it to \
         `talk::NEVER`; if not, to ALLOWED here, or to talk_tools_outside.txt: {unsorted:?}"
    );
    let gone: Vec<&String> = outside.iter().filter(|tool| !all.contains(*tool)).collect();
    assert!(gone.is_empty(), "no longer tools: {gone:?}");
    let refused: Vec<&String> = outside.iter().filter(|tool| !offered(tool)).collect();
    assert!(refused.is_empty(), "never offered a talk: {refused:?}");
    let senders: Vec<String> = service
        .tools
        .names()
        .into_iter()
        .filter(|tool| offered(tool))
        .filter(|tool| {
            matches!(
                surface_effect_of(&service.tools, tool, &serde_json::json!({})),
                Some(SurfaceEffect::Writes { .. })
            )
        })
        .collect();
    assert_eq!(
        senders,
        ["messaging.send"],
        "offered a talk, though the gate refuses it: `talk::NEVER` names what messages people"
    );
}
