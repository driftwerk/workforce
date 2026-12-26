//! Every table column shaped like a person's identity, in every crate's
//! Postgres migrations and inline SQLite schema, must be claimed by a
//! [`Category`] or declared not personal with a reason. A store added later
//! with an identity column fails here until it is registered.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::Category;

/// `(crate, table, column)`.
type Column = (String, String, String);

#[derive(Debug, Clone, Copy)]
enum Claim {
    By(Category),
    NotPersonal(&'static str),
}

use Category as C;
use Claim::{By, NotPersonal};

const INSTANCE: &str = "a hub instance holding a lease or claim, not a person";

const CLAIMS: &[(&str, &str, &str, Claim)] = &[
    ("common", "artifact_shares", "user_id", By(C::Artifacts)),
    ("common", "artifacts", "owner_id", By(C::Artifacts)),
    ("common", "artifacts", "created_by", By(C::AuditRecords)),
    (
        "common",
        "artifacts",
        "last_modified_by",
        By(C::AuditRecords),
    ),
    ("common", "audit_log", "actor", By(C::AuditRecords)),
    ("common", "cost_records", "identity_id", By(C::CostLedger)),
    ("common", "cost_records", "payer", By(C::CostLedger)),
    (
        "common",
        "def_revisions",
        "owner_identity_id",
        By(C::Definitions),
    ),
    ("common", "def_revisions", "edited_by", By(C::AuditRecords)),
    (
        "common",
        "def_shares",
        "owner_identity_id",
        By(C::Definitions),
    ),
    ("common", "def_shares", "principal_id", By(C::Definitions)),
    (
        "common",
        "def_shares",
        "principal_type",
        NotPersonal("whether principal_id is a user or a team"),
    ),
    ("common", "def_shares", "granted_by", By(C::AuditRecords)),
    ("common", "lesson_events", "identity_id", By(C::Signals)),
    (
        "common",
        "monitor_channel_blocks",
        "owner",
        By(C::Definitions),
    ),
    ("common", "monitor_cursors", "owner", By(C::Definitions)),
    ("common", "monitor_dispatches", "owner", By(C::Definitions)),
    (
        "common",
        "monitor_source_state",
        "owner",
        By(C::Definitions),
    ),
    (
        "common",
        "policy_proposals",
        "reviewed_by",
        By(C::AuditRecords),
    ),
    (
        "common",
        "quarantine_entries",
        "reviewed_by",
        NotPersonal("dormant: nothing in the hub writes quarantine entries"),
    ),
    (
        "common",
        "quarantine_entries",
        "sender_id",
        NotPersonal("dormant: nothing in the hub writes quarantine entries"),
    ),
    (
        "common",
        "relationship_events",
        "identity_id",
        By(C::Signals),
    ),
    (
        "common",
        "response_claims",
        "claimed_by",
        NotPersonal(INSTANCE),
    ),
    ("common", "desk_reads", "owner", By(C::Sessions)),
    ("common", "sessions", "owner", By(C::Sessions)),
    ("common", "sessions", "turn_run_as", By(C::Sessions)),
    ("common", "sessions", "turn_bill_to", By(C::Sessions)),
    (
        "common",
        "sessions",
        "turn_principal_token",
        NotPersonal("the token of the turn a principal was written for"),
    ),
    ("common", "task_telemetry", "identity_id", By(C::CostLedger)),
    ("common", "tasks", "assignee", NotPersonal("an agent id")),
    (
        "common",
        "trigger_endpoints",
        "owner_identity_id",
        By(C::Definitions),
    ),
    (
        "common",
        "turn_claims",
        "owner_instance",
        NotPersonal(INSTANCE),
    ),
    (
        "common",
        "knowledge_pass_slot",
        "claimed_by",
        NotPersonal(INSTANCE),
    ),
    (
        "common",
        "workflow_defs",
        "owner_identity_id",
        By(C::Definitions),
    ),
    (
        "common",
        "workflow_defs",
        "run_as_identity_id",
        By(C::Definitions),
    ),
    (
        "common",
        "workflow_defs",
        "last_modified_by",
        By(C::Definitions),
    ),
    (
        "common",
        "workflow_instances",
        "owner_instance",
        NotPersonal(INSTANCE),
    ),
    // Whose plan background work drew on: kept 35 days, then pruned.
    ("common", "work_use", "payer", By(C::RetentionBound)),
    (
        "desk",
        "access_activity",
        "decided_by",
        NotPersonal("how a call was decided: rule, grant, session, person, classifier or on its own"),
    ),
    ("desk", "access_activity", "person", By(C::DeskActivity)),
    (
        "desk",
        "charges",
        "released_by",
        NotPersonal("who let a session go: `person` or `boss`, never an id"),
    ),
    (
        "desk",
        "access_grants",
        "person",
        NotPersonal("`you`, the one person of the Desk whose own hub this is"),
    ),
    (
        "desk",
        "access_on_its_own",
        "scope",
        NotPersonal("what an agent's level covers: a whole kind of action, or one folder, host or site"),
    ),
    (
        "desk",
        "boss_grants",
        "members",
        NotPersonal("this engine's sessions in a bossed group, by session id, never a person's"),
    ),
    (
        "desk",
        "breakers",
        "subject",
        NotPersonal("the session, agent or spend total a breaker holds, never a person's id"),
    ),
    (
        "desk",
        "budgets",
        "scope",
        NotPersonal("what a budget counts: Desk, a default, or one session or agent"),
    ),
    (
        "desk",
        "handovers",
        "drafted_by",
        NotPersonal("the boss agent that drafted a handover note, or Desk, as a party"),
    ),
    (
        "desk",
        "line_messages",
        "sender",
        NotPersonal("a session, the overseer agent, or `you`, the one person of the Desk"),
    ),
    (
        "desk",
        "typed_prompts",
        "sender",
        NotPersonal("the boss agent or agent that typed a prompt into a session, never a person's id"),
    ),
    (
        "desk",
        "boss_decisions",
        "owner",
        NotPersonal("`you`, the one person of the Desk whose own hub this is"),
    ),
    (
        "desk",
        "boss_open_items",
        "owner",
        NotPersonal("`you`, the one person of the Desk whose own hub this is"),
    ),
    (
        "desk",
        "boss_preferences",
        "owner",
        NotPersonal("`you`, the one person of the Desk whose own hub this is"),
    ),
    (
        "desk",
        "boss_preferences",
        "boss_scope",
        NotPersonal("which boss a preference is for: `main` or a sidebar group's id"),
    ),
    (
        "desk",
        "boss_preferences",
        "scope",
        NotPersonal("what a preference covers: all, a group, or a repository"),
    ),
    (
        "desk",
        "boss_directive_asks",
        "owner",
        NotPersonal("`you`, the one person of the Desk whose own hub this is"),
    ),
    (
        "desk",
        "boss_directive_asks",
        "boss_scope",
        NotPersonal("which boss the directives are asked for: `main` or a sidebar group's id"),
    ),
    (
        "desk",
        "boss_held_cards",
        "post_by",
        NotPersonal("the time a held needs-you goes out by, not a party"),
    ),
    (
        "desk",
        "boss_open_items",
        "prefer_scope",
        NotPersonal("what an \"always\" answer's preference covers: all, a group, or a repository"),
    ),
    (
        "desk",
        "needs_you_sources",
        "changed_by",
        NotPersonal("where a Needs you source was last changed (desk or chat), not who"),
    ),
    (
        "desk",
        "needs_you_sources",
        "scope",
        NotPersonal(
            "which accounts, senders, channels and boards a Needs you source counts: the \
             settings of the one person whose own hub this is, never a hub user's identity",
        ),
    ),
    (
        "desk",
        "boss_open_items",
        "closed_by",
        NotPersonal("which side closed it (person, session, boss, superseded, lapsed), not who"),
    ),
    (
        "desk",
        "boss_assignments",
        "closed_by",
        NotPersonal(
            "which side closed a boss's assignment (boss, session, desk, restart, person), not who",
        ),
    ),
    (
        "desk",
        "boss_watches",
        "person",
        NotPersonal(
            "`you`, the one person of the Desk whose own hub this is, whose boss's waits these are; told ones go within days",
        ),
    ),
    (
        "desk",
        "boss_holds",
        "owner",
        NotPersonal("`you`, the one person of the Desk whose own hub this is, whose directive holds the session"),
    ),
    (
        "desk",
        "pr_reviews",
        "owner",
        NotPersonal("the GitHub account or organisation a reviewed pull request's repository is under"),
    ),
    (
        "desk",
        "pr_review_sessions",
        "owner",
        NotPersonal("the GitHub account or organisation a reviewed pull request's repository is under"),
    ),
    (
        "desk",
        "session_pulls",
        "owner",
        NotPersonal("the GitHub account or organisation the repository of a pull request a session works on is under"),
    ),
    (
        "desk",
        "session_accounts",
        "owner",
        NotPersonal("`you`, the one person of the Desk whose own hub this is"),
    ),
    (
        "desk",
        "session_accounts",
        "asked_by",
        NotPersonal("who asked for a session, in words: `you` or a boss's name, with the time"),
    ),
    ("desk", "attachments", "owner", By(C::Sessions)),
    // What a person's monitor saw, waiting to be told: its monitor's state,
    // as its dispatches and cursors are.
    ("desk", "monitor_held", "owner", By(C::Definitions)),
    ("desk", "connections", "person", By(C::Vault)),
    // A sign-in to one of those connections, under way: it goes with them.
    ("desk", "connection_flows", "person", By(C::Vault)),
    ("desk", "sync_hubs", "person", By(C::Vault)),
    ("desk", "desk_phones", "person", By(C::DeskPhones)),
    ("desk", "desk_phone_pairings", "person", By(C::DeskPhones)),
    ("desk", "desk_phone_switches", "person", By(C::DeskPhones)),
    (
        "desk",
        "engine_account_identities",
        "identity",
        NotPersonal(
            "a hash naming which Anthropic account one of the Desk's own engine accounts is, \
             never a hub identity; the row goes with its engine account",
        ),
    ),
    (
        "desk",
        "engine_account_identities",
        "linked_by",
        NotPersonal("how that was learnt: \"manual\" or \"usage\", never who"),
    ),
    (
        "desk",
        "memory_items",
        "superseded_by",
        NotPersonal("the memory item that replaced this one, never who replaced it"),
    ),
    (
        "desk",
        "plan_facts",
        "made_by",
        NotPersonal("the boss agent or `you`, the one person of the Desk, as a party"),
    ),
    (
        "desk",
        "plans",
        "met_by",
        NotPersonal("how a goal was met: `result` or `person`, never an id"),
    ),
    (
        "desk",
        "plan_revisions",
        "made_by",
        NotPersonal("the boss agent or `you`, the one person of the Desk, as a party"),
    ),
    (
        "desk",
        "reads",
        "owner",
        NotPersonal("`you`, the one person of the Desk whose own hub this is"),
    ),
    (
        "desk",
        "rooms",
        "default_member",
        NotPersonal("an agent, as its hub/agent key"),
    ),
    (
        "desk",
        "rooms",
        "members",
        NotPersonal("the room's agents, as hub/agent keys"),
    ),
    (
        "desk",
        "activity",
        "actor",
        NotPersonal("an agent, a session, the overseer, or \"you\" — never a person's id"),
    ),
    (
        "desk",
        "activity",
        "subject",
        NotPersonal("the agent or session an event is about"),
    ),
    (
        "desk",
        "tickets",
        "assignee",
        NotPersonal("the session or agent a ticket is assigned to, never a person's id"),
    ),
    (
        "desk",
        "tickets",
        "created_by",
        NotPersonal("a session, the overseer, or `you`, the one person of the Desk"),
    ),
    (
        "desk",
        "ticket_files",
        "added_by",
        NotPersonal("the issue's tracker, a session, or `you`, the one person of the Desk"),
    ),
    (
        "desk",
        "ticket_comments",
        "posted_by",
        NotPersonal("a session, an agent, or `you`, the one person of the Desk"),
    ),
    (
        "desk",
        "suggestions",
        "subject",
        NotPersonal("the agent or session a suggestion is about"),
    ),
    (
        "hub-core",
        "budget_overrides",
        "scope",
        By(C::BudgetOverrides),
    ),
    (
        "hub-core",
        "budget_overrides",
        "created_by",
        By(C::AuditRecords),
    ),
    (
        "hub-core",
        "budget_override_audit",
        "actor",
        By(C::AuditRecords),
    ),
    (
        "hub-core",
        "budget_override_audit",
        "scope",
        By(C::AuditRecords),
    ),
    ("hub-core", "user_settings", "identity_id", By(C::LlmRoutes)),
    (
        "hub-core",
        "user_agent_settings",
        "identity_id",
        By(C::LlmRoutes),
    ),
    (
        "hub-core",
        "llm_route_changes",
        "identity_id",
        By(C::AuditRecords),
    ),
    (
        "hub-core",
        "llm_route_changes",
        "actor",
        By(C::AuditRecords),
    ),
    ("hub", "job_runs", "owner", By(C::ScheduledJobs)),
    ("hub", "collections", "scope_kind", By(C::Documents)),
    ("hub", "collections", "scope_id", By(C::Documents)),
    ("hub", "documents", "scope_kind", By(C::Documents)),
    ("hub", "documents", "scope_id", By(C::Documents)),
    ("hub", "documents", "created_by", By(C::AuditRecords)),
    (
        "hub",
        "documents",
        "lease_owner",
        NotPersonal("the run or replica holding a claim"),
    ),
    ("hub", "documents_default", "scope_kind", By(C::Documents)),
    ("hub", "documents_default", "scope_id", By(C::Documents)),
    (
        "hub",
        "documents_default",
        "created_by",
        By(C::AuditRecords),
    ),
    (
        "hub",
        "documents_default",
        "lease_owner",
        NotPersonal("the run or replica holding a claim"),
    ),
    ("hub", "column_people", "person", By(C::KnowHow)),
    // A boss's conversation with a person, kept with their sessions; its
    // inbox, watches, work list and transcript go with it.
    ("hub", "conversations", "person", By(C::Sessions)),
    (
        "hub",
        "conversations",
        "scope",
        NotPersonal("what a boss oversees: `main`, or a bossed group's key"),
    ),
    (
        "hub",
        "work_items",
        "held_by",
        NotPersonal("the conversation of a boss's family that acts on a work item, by its id"),
    ),
    // The person's stop of all their bosses' conversations, forgotten and
    // moved with them.
    ("hub", "stops", "person", By(C::Sessions)),
    (
        "hub",
        "update_settings",
        "updated_by",
        NotPersonal("where the person's settings were changed: `desk` or `chat`"),
    ),
    // What a person's Desk shared with this hub's agents (Sees,
    // `desk_knows`): erased with their decisions.
    ("hub", "items", "person", By(C::DecisionRecords)),
    ("hub", "owners", "person", By(C::DecisionRecords)),
    ("hub", "daily", "person", By(C::DecisionRecords)),
    ("hub", "handed", "person", By(C::DecisionRecords)),
    ("hub", "checked_in", "person", By(C::DecisionRecords)),
    (
        "hub",
        "handed",
        "taken_by",
        NotPersonal("the Desk (its engine) that took the request"),
    ),
    ("hub", "identity_pictures", "identity_id", By(C::Pictures)),
    // What an agent keeps sealed to a person (`sealed`): erased, merged
    // and counted with their memories.
    ("hub", "data_keys", "identity_id", By(C::Memories)),
    ("hub", "items", "identity_id", By(C::Memories)),
    ("hub", "entries", "owner", By(C::Library)),
    ("hub", "feed_watches", "person", By(C::Library)),
    ("hub", "action_log", "owner", By(C::Library)),
    ("hub", "dashboards", "owner", By(C::Library)),
    ("hub", "dashboards_started", "owner", By(C::Library)),
    ("hub", "calendars", "owner", By(C::Calendars)),
    ("hub", "views", "owner", By(C::Calendars)),
    ("hub", "notices", "owner", By(C::Notifications)),
    ("hub", "notice_keys", "owner", By(C::Notifications)),
    ("hub", "notice_prefs", "owner", By(C::Notifications)),
    ("hub", "promises", "owner", By(C::Notifications)),
    ("hub", "bulk_jobs", "owner", By(C::MailJobs)),
    ("hub", "intents", "person", By(C::KnowHow)),
    ("hub", "provenance", "person", By(C::KnowHow)),
    ("hub", "records", "person", By(C::DecisionRecords)),
    ("hub", "interventions", "person", By(C::DecisionRecords)),
    ("hub", "interventions", "actor", By(C::DecisionRecords)),
    ("hub", "pending_approvals", "requester_id", By(C::Approvals)),
    (
        "hub",
        "pending_approvals",
        "content_scope",
        NotPersonal("the content guard the asking turn ran under, erased with its row"),
    ),
    ("hub", "turns", "owner", By(C::Signals)),
    (
        "hub",
        "turns",
        "subject",
        NotPersonal("the agent or Desk session a turn is of"),
    ),
    (
        "hub",
        "turns",
        "subject_doc",
        NotPersonal("the agent or Desk session a turn is of"),
    ),
    ("hub", "plan_readings", "owner", By(C::Signals)),
    ("hub", "gists", "owner", By(C::Signals)),
    (
        "hub",
        "gists",
        "subject",
        NotPersonal("the agent or Desk session a gist is of"),
    ),
    (
        "hub",
        "gists_forgotten",
        "subject",
        NotPersonal("the Desk session whose memory the person had forgotten"),
    ),
    ("hub", "summaries", "owner", By(C::Signals)),
    ("hub", "allows", "person", By(C::PermissionRules)),
    ("hub", "reading", "person", By(C::PermissionRules)),
    ("hub", "quotes", "person", By(C::PermissionRules)),
    ("hub", "sending", "person", By(C::PermissionRules)),
    ("hub", "drafts", "person", By(C::PermissionRules)),
    ("hub", "grants", "person", By(C::PermissionRules)),
    (
        "hub",
        "grants",
        "scope",
        NotPersonal("whether a pair's OK is for one talk, always or until a date"),
    ),
    ("hub", "talks", "person", By(C::PermissionRules)),
    ("hub", "reads", "person", By(C::PermissionRules)),
    ("hub", "settings", "person", By(C::PermissionRules)),
    ("hub", "presence", "identity_id", By(C::Devices)),
    (
        "hub",
        "pending_approvals",
        "resolved_by",
        By(C::AuditRecords),
    ),
    (
        "hub",
        "pending_approval_targets",
        "approver_id",
        By(C::Approvals),
    ),
    (
        "hub",
        "pending_approval_targets",
        "slack_user_id",
        By(C::Approvals),
    ),
    ("hub", "approval_trust", "person", By(C::Approvals)),
    ("hub-core", "vault_entries", "scope", By(C::Vault)),
    ("hub-core", "vault_audit", "scope", By(C::AuditRecords)),
    (
        "hub-core",
        "vault_scopes",
        "scope",
        NotPersonal("which vault: global or an agent's"),
    ),
    (
        "identity",
        "identity_lifecycle_ops",
        "subject",
        By(C::AuditRecords),
    ),
    (
        "identity",
        "identity_lifecycle_ops",
        "actor",
        By(C::AuditRecords),
    ),
    (
        "identity",
        "remote_mcp_tokens",
        "identity_id",
        By(C::RemoteMcpTokens),
    ),
    ("identity", "teams", "creator_id", By(C::Teams)),
    ("identity", "teams", "members", By(C::Teams)),
    ("memory", "memories", "identity_id", By(C::Memories)),
    (
        "memory",
        "memories",
        "owner",
        NotPersonal("the agent the memory belongs to"),
    ),
    (
        "orchestrator",
        "workflow_defs",
        "owner_identity_id",
        By(C::Definitions),
    ),
    (
        "pairing",
        "approved_devices",
        "let_in_by",
        NotPersonal("the device that let another in"),
    ),
    (
        "pairing",
        "device_invites",
        "let_in_by",
        NotPersonal("the device that invites another"),
    ),
    (
        "pairing",
        "device_invites",
        "person_id",
        NotPersonal("whose device gave an invitation, which no one else's account takes up"),
    ),
    (
        "pairing",
        "channel_allowlist",
        "sender_id",
        By(C::ChannelAllowlist),
    ),
    (
        "pairing",
        "channel_allowlist",
        "sender_name",
        By(C::ChannelAllowlist),
    ),
    (
        "pairing",
        "channel_allowlist",
        "added_by",
        By(C::AuditRecords),
    ),
    (
        "pairing",
        "channel_pairing_requests",
        "sender_id",
        By(C::RetentionBound),
    ),
    (
        "pairing",
        "channel_pairing_requests",
        "sender_name",
        By(C::RetentionBound),
    ),
    (
        "pairing",
        "channel_pairing_requests",
        "approved_by",
        By(C::AuditRecords),
    ),
    (
        "pairing",
        "device_pairing_requests",
        "identity_hint",
        By(C::RetentionBound),
    ),
    (
        "pairing",
        "device_pairing_requests",
        "requester",
        NotPersonal("a keyed digest of the client address, held only while the request waits"),
    ),
    (
        "pairing",
        "device_pairing_requests",
        "approved_by",
        By(C::AuditRecords),
    ),
    (
        "pairing",
        "node_pairing_requests",
        "approved_by",
        By(C::AuditRecords),
    ),
    (
        "permissions",
        "identity_role_membership",
        "identity_id",
        By(C::RoleGrants),
    ),
    (
        "permissions",
        "identity_role_membership",
        "granted_by",
        By(C::AuditRecords),
    ),
    (
        "permissions",
        "permission_rules",
        "scope_type",
        By(C::PermissionRules),
    ),
    (
        "permissions",
        "permission_rules",
        "scope_id",
        By(C::PermissionRules),
    ),
    (
        "permissions",
        "permission_rules",
        "created_by",
        By(C::AuditRecords),
    ),
    (
        "permissions",
        "capability_override",
        "updated_by",
        By(C::AuditRecords),
    ),
    (
        "permissions",
        "capability_override_audit",
        "actor_id",
        By(C::AuditRecords),
    ),
    (
        "permissions",
        "custom_role",
        "created_by",
        By(C::AuditRecords),
    ),
    (
        "self-learning",
        "self_learning_items",
        "created_by",
        By(C::AuditRecords),
    ),
    (
        "self-learning",
        "self_learning_items",
        "reviewed_by",
        By(C::AuditRecords),
    ),
    (
        "self-learning",
        "self_learning_items",
        "superseded_by",
        NotPersonal("the item that replaced this one"),
    ),
    (
        "self-learning",
        "deep_nodes",
        "created_by",
        By(C::AuditRecords),
    ),
    (
        "self-learning",
        "deep_nodes",
        "reviewed_by",
        By(C::AuditRecords),
    ),
    (
        "self-learning",
        "deep_nodes",
        "superseded_by",
        NotPersonal("the node that replaced this one"),
    ),
    (
        "training",
        "training_corpora",
        "scope_kind",
        By(C::TrainingCorpora),
    ),
    (
        "training",
        "training_corpora",
        "scope_id",
        By(C::TrainingCorpora),
    ),
    (
        "training",
        "training_corpora",
        "created_by",
        By(C::AuditRecords),
    ),
    (
        "training",
        "training_documents",
        "uploaded_by",
        By(C::AuditRecords),
    ),
];

fn workspace_crates() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .to_path_buf()
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if name != "target" && name != "node_modules" {
                files(&path, out);
            }
        } else if path
            .extension()
            .is_some_and(|ext| ext == "sql" || ext == "rs")
        {
            out.push(path);
        }
    }
}

/// Whether a column name reads as naming a person.
fn identity_shaped(column: &str) -> bool {
    const WORDS: [&str; 19] = [
        "owner",
        "person",
        "user",
        "identity",
        "creator",
        "requester",
        "approver",
        "principal",
        "member",
        "members",
        "sender",
        "payer",
        "actor",
        "assignee",
        "reviewer",
        "editor",
        "operator",
        "subject",
        "scope",
    ];
    let parts: Vec<&str> = column.split('_').collect();
    column.ends_with("_by")
        || column == "run_as"
        || column.contains("run_as")
        || column.contains("bill_to")
        || parts.iter().any(|part| WORDS.contains(part))
}

/// The identity-shaped columns `sql` declares: in `CREATE TABLE` bodies and
/// `ALTER TABLE … ADD COLUMN`.
fn declared(crate_name: &str, sql: &str) -> Vec<Column> {
    let lower = sql.to_lowercase();
    let mut found = Vec::new();
    let mut rest = lower.as_str();
    while let Some(at) = rest.find("create table") {
        rest = &rest[at + "create table".len()..];
        let header = rest
            .trim_start()
            .trim_start_matches("if not exists")
            .trim_start();
        let table = header
            .split(|c: char| c.is_whitespace() || c == '(')
            .next()
            .unwrap_or("")
            .rsplit('.')
            .next()
            .unwrap_or("")
            .trim_matches('"')
            .to_string();
        let Some(open) = header.find('(') else {
            continue;
        };
        let mut depth = 0usize;
        let mut end = open;
        for (i, ch) in header[open..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + i;
                        break;
                    }
                }
                _ => {}
            }
        }
        for line in header[open + 1..end].split([',', '\n']) {
            let column = line
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches('"');
            let keyword = matches!(
                column,
                "primary" | "foreign" | "unique" | "constraint" | "check" | "references" | ""
            );
            if !keyword
                && column
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                && identity_shaped(column)
            {
                found.push((crate_name.to_string(), table.clone(), column.to_string()));
            }
        }
    }
    let mut rest = lower.as_str();
    while let Some(at) = rest.find("alter table") {
        rest = &rest[at + "alter table".len()..];
        let statement = rest.split(';').next().unwrap_or("");
        let table = statement
            .split_whitespace()
            .find(|w| *w != "if" && *w != "exists" && *w != "only")
            .unwrap_or("")
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_string();
        for clause in statement.split("add column").skip(1) {
            let column = clause
                .split_whitespace()
                .find(|w| !matches!(*w, "if" | "not" | "exists"))
                .unwrap_or("")
                .trim_matches('"');
            if identity_shaped(column) {
                found.push((crate_name.to_string(), table.clone(), column.to_string()));
            }
        }
    }
    found
}

fn scan() -> BTreeSet<Column> {
    let root = workspace_crates();
    let mut paths = Vec::new();
    files(&root, &mut paths);
    paths
        .into_iter()
        .filter(|path| !path.ends_with("identity_lifecycle/schema_guard.rs"))
        .flat_map(|path| {
            let crate_name = path
                .strip_prefix(&root)
                .ok()
                .and_then(|p| p.components().next())
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .unwrap_or_default();
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            declared(&crate_name, &text)
        })
        .collect()
}

#[test]
fn the_scanner_finds_the_columns_it_must() {
    let found = scan();
    for (krate, table, column) in [
        ("common", "sessions", "owner"),
        ("common", "workflow_defs", "owner_identity_id"),
        ("hub", "pending_approval_targets", "approver_id"),
        ("identity", "remote_mcp_tokens", "identity_id"),
        ("memory", "memories", "identity_id"),
        ("common", "cost_records", "identity_id"),
    ] {
        assert!(
            found.contains(&(krate.into(), table.into(), column.into())),
            "the scan misses {krate}.{table}.{column}"
        );
    }
    let invented = declared(
        "example",
        "CREATE TABLE IF NOT EXISTS widgets (id TEXT PRIMARY KEY, owner_id TEXT NOT NULL);\n\
         ALTER TABLE widgets ADD COLUMN IF NOT EXISTS approved_by TEXT;",
    );
    assert_eq!(
        invented,
        [
            ("example".into(), "widgets".into(), "owner_id".into()),
            ("example".into(), "widgets".into(), "approved_by".into()),
        ]
    );
    assert!(unclaimed(&invented.into_iter().collect()).len() == 2);
}

fn unclaimed(found: &BTreeSet<Column>) -> Vec<String> {
    found
        .iter()
        .filter(|(krate, table, column)| {
            !CLAIMS
                .iter()
                .any(|(k, t, c, _)| k == krate && t == table && c == column)
        })
        .map(|(krate, table, column)| format!("{krate}.{table}.{column}"))
        .collect()
}

#[test]
fn every_identity_column_is_claimed_by_a_category_or_declared_not_personal() {
    let missing = unclaimed(&scan());
    assert!(
        missing.is_empty(),
        "register these in a category's holding (or declare them not personal, with why):\n  {}",
        missing.join("\n  ")
    );
}

#[test]
fn every_claim_still_names_a_column_that_exists() {
    let found = scan();
    let stale: Vec<String> = CLAIMS
        .iter()
        .filter(|(k, t, c, _)| !found.contains(&(k.to_string(), t.to_string(), c.to_string())))
        .map(|(k, t, c, claim)| format!("{k}.{t}.{c} ({claim:?})"))
        .collect();
    assert!(
        stale.is_empty(),
        "claims for columns that are gone:\n  {}",
        stale.join("\n  ")
    );
}

#[test]
fn every_claim_names_a_category_or_says_why_it_is_not_personal() {
    for (krate, table, column, claim) in CLAIMS {
        match claim {
            By(category) => assert!(Category::ALL.contains(category)),
            NotPersonal(why) => assert!(
                !why.trim().is_empty(),
                "{krate}.{table}.{column} needs a reason"
            ),
        }
    }
}
