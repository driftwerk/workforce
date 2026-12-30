//! A talk: a turn an agent here takes for a person because an agent on
//! another hub, speaking for them, asked it (DW-1252). It runs as the person
//! with a member's powers at most, asks nobody anything, and starts nothing
//! that outlives it.
//!
//! What holds is read from the turn's session key, never from who the person
//! is, so their other conversations keep all their powers while a talk runs,
//! and a turn resumed on the session is held as the first was.

use serde_json::Value;

use crate::runner::{CURRENT_PLATFORM_USER_ID, CURRENT_SESSION_KEY, CURRENT_USER_ID};
use crate::tools::registry::ToolRegistry;
use crate::tools::SurfaceEffect;

/// The prefix of a talk's channel, `talk:<person>:<its own id>`.
pub const CHANNEL_PREFIX: &str = "talk:";

/// The channel of `person`'s talk `talk`. Each has its own, as a person has
/// one open session on a channel: on a shared one, a second talk would close
/// the first and be given what the first says next. The same talk always has
/// the same one, so a message sent again finds the session it began.
pub fn channel(person: &str, talk: uuid::Uuid) -> String {
    format!("{CHANNEL_PREFIX}{person}:{talk}")
}

/// Whose talk `channel` is, when it is a talk's.
pub fn person_of(channel: &str) -> Option<&str> {
    channel
        .strip_prefix(CHANNEL_PREFIX)?
        .rsplit_once(':')
        .filter(|(person, id)| !person.is_empty() && !id.is_empty())
        .map(|(person, _)| person)
}

/// Whether `channel` is a talk's.
pub fn is_channel(channel: &str) -> bool {
    channel.starts_with(CHANNEL_PREFIX)
}

/// The session key a turn on `channel` is set up and tidied up under, given
/// that of whatever `began` it: a talk's own, so it is held from its first
/// step to its last.
pub fn key_for_turn(channel: &str, began: Option<String>) -> Option<String> {
    match is_channel(channel) {
        true => Some(channel.to_string()),
        false => began,
    }
}

/// Tools that hand work to another run: a sub-agent, another agent, a
/// workflow, a coding session, a scheduled or watching job, a reviewer.
pub const DELEGATING: &[&str] = &[
    "subagent",
    "investigate",
    "advisor",
    "research_report",
    "workflow",
    "workflow.*",
    "playbook",
    "playbook.*",
    "coding.*",
    "agent.*",
    "agent_message",
    "scheduler",
    "scheduler.*",
    "reminder",
    "heartbeat.*",
    "watch",
    "monitor",
    "monitor.*",
];

/// What else a talk never does.
const NEVER: &[&str] = &[
    // Speak to a further agent.
    "agents.*",
    "talk.*",
    // Ask for, or give, the person's or an admin's OK.
    "approval.*",
    "email.confirm",
    "policy.*",
    "slack.draft",
    "theme.propose",
    "theme.revise",
    "wasm_skill.ask_grant",
    // Read or change what is secret, or how the person is signed in.
    "secret.*",
    "vault.*",
    "chatgpt.*",
    "claude_code.*",
    "codex.*",
    "connections.*",
    "calendar.connect",
    "email.setup",
    "freeagent.setup",
    "google.setup",
    "mcp.authorize",
    "slack.app_configure",
    "slack.app_scaffold",
    "slack.connect",
    "slack.disconnect",
    "slack.user_token_clear",
    "slack.user_token_set",
    "spotify.setup",
    // Read or change the person's other conversations, or what is only
    // theirs to be shown.
    "activity_history",
    "bank.*",
    "relationship_status",
    "session.set_label",
    "sessions",
    // Act on the person's Desk and devices, or in a browser that may hold
    // their sign-ins.
    "browser.*",
    "calendar.change",
    "calendar.save_view",
    "chrome.*",
    "crew.*",
    "desk.*",
    "desk_work.*",
    "node_invoke",
    "pairing.*",
    // Write to a chat, a mailbox's correspondents or a shared folder: what
    // the person's own conversation asks them about. The gate refuses such a
    // write by what the tool says of it too ([`send_refusal`]), and leaves
    // `messaging.send` its one use. A service's own `api` reaches all it
    // offers, sends included; what Datadog is told mails whoever it names.
    "datadog.api",
    "datadog.downtimes_create",
    "datadog.events_post",
    "datadog.monitors_create",
    "datadog.monitors_update",
    "email.forward",
    "email.send",
    "email.unsubscribe",
    "freeagent.api",
    "freeagent.credit_note_send_email",
    "freeagent.estimate_send_email",
    "freeagent.invoice_send_email",
    // Marking one sent or scheduled may have FreeAgent mail its customer.
    "freeagent.credit_note_transition",
    "freeagent.estimate_transition",
    "freeagent.invoice_transition",
    "github.api",
    "google.calendar.create",
    "google.calendar.delete",
    "google.calendar.update",
    "google.chat.dm_send",
    "google.chat.messages_send",
    "google.chat.reactions_create",
    "google.chat.reactions_delete",
    "google.chat.spaces_create",
    "google.drive.share",
    "google.gmail.draft_send",
    "google.gmail.filter_create",
    "google.gmail.send",
    "google.gmail.vacation_set",
    "grafana.api",
    "hubspot.api",
    "jira.api",
    "linear.issue_subscribe",
    "messaging.delete",
    "messaging.edit",
    "messaging.pin",
    "messaging.send_file",
    "messaging.unpin",
    "messaging.upload_file",
    // A page's form or script sends anything, anywhere.
    "obscura.click",
    "obscura.evaluate",
    "obscura.fill",
    "obscura.press_key",
    "obscura.select_option",
    "obscura.type",
    "postmark.api",
    "postmark.bounce_activate",
    "postmark.email_send",
    "postmark.email_send_batch",
    "postmark.email_send_template",
    "postmark.suppressions_add",
    "postmark.suppressions_delete",
    "reactions.*",
    "sendgrid.api",
    "sendgrid.email_send",
    "sendgrid.email_send_batch",
    "sendgrid.suppression_delete",
    "sendgrid.unsubscribes_add",
    "slack.archive_channel",
    "slack.create_channel",
    "slack.delete_file",
    "slack.delete_message",
    "slack.invite_to_channel",
    "slack.kick_from_channel",
    "slack.pin_message",
    "slack.react",
    "slack.rename_channel",
    "slack.send",
    "slack.set_channel_metadata",
    "slack.unarchive_channel",
    "slack.unpin_message",
    "slack.update_message",
    "slack.upload_file",
    "xero.invoice_email",
    // Write files, which the agent's later conversations read, or a
    // database.
    "code.edit",
    "code.find_replace",
    "code.refactor",
    "filesystem.edit",
    "filesystem.trash",
    "filesystem.write",
    "github.clone",
    "database.execute",
    // Spend on a paid service beyond the turn's own model.
    "generate_image",
    "generate_speech",
    "generate_video",
    "elevenlabs.music",
    "elevenlabs.sound_effect",
    "elevenlabs.speech",
    "fish_audio.speech",
    "seedance.video",
    "seedream.image",
    // Leave something running: a job, a promise, an environment, an index
    // pass, a rule or a feed that refreshes by itself.
    "dashboard.*",
    "email.rules",
    "email.sort_rule_save",
    "env.*",
    "freeagent.timeslip_timer_start",
    "github.workflow_rerun",
    "jobs",
    "knowledge.index",
    "knowledge.refresh_index",
    "library.*",
    "notify",
    "pipeline.*",
    "projects.*",
    // Change what the agent is, knows or does in later conversations: its
    // skills, servers and settings, and what it learned of the person.
    "deep_expertise.record_node",
    "identity.jira_choose_me",
    "identity.linear_choose_me",
    "knowledge.delete",
    "mcp.install",
    "mcp.set_tools",
    "mcp.uninstall",
    "mcp.update",
    "mcp.workspace_add",
    "messaging.set_mode",
    "notes",
    "pricing.update",
    "read_source.enable",
    "remember_preference",
    "role.*",
    "self_learning.record",
    "sentinel.integrity",
    "set_report_theme",
    "skill.*",
    "stats.set_model_preference",
    "store.*",
    "system.*",
    "training_add",
    "voice.speed",
    "wasm_skill.*",
];

/// Tools whose `action` decides, and the ones a talk may take. Any other
/// would teach the agent another agent's words as the person's, read back
/// their conversations, share for them, or change a setting.
const ACTIONS: &[(&str, &[&str])] = &[
    ("artifact", &["artifact.create"]),
    ("budget", &["status"]),
    ("compaction", &["get", "status"]),
    ("email.contacts", &["list", "search"]),
    ("email.sort_rules", &["list"]),
    ("know_how", &["search", "list"]),
    ("memory", &["recall", "count"]),
];

/// Whether `pattern` (a name, or `family.*`) names `tool`.
pub fn names(pattern: &str, tool: &str) -> bool {
    match pattern.strip_suffix(".*") {
        Some(family) => tool
            .strip_prefix(family)
            .is_some_and(|rest| rest.starts_with('.')),
        None => pattern == tool,
    }
}

/// Whether a talk's turn is offered `tool` at all.
pub fn offered(tool: &str) -> bool {
    !DELEGATING.iter().chain(NEVER).any(|p| names(p, tool))
}

/// Whether a talk's turn is offered `tool` as `tools` holds it: one the hub
/// made itself ([`crate::tools::Tool::made_elsewhere`]), and [`offered`].
pub fn offered_from(tools: &ToolRegistry, tool: &str) -> bool {
    offered(tool) && tools.get(tool).is_some_and(|t| !t.made_elsewhere())
}

/// Whose talk the turn in scope is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    Other,
    Talk,
    /// Its session is a talk's, but not the person's it runs as.
    Unidentified,
}

fn turn() -> Turn {
    CURRENT_SESSION_KEY
        .try_with(|key| {
            let theirs = || {
                CURRENT_USER_ID
                    .try_with(|user| person_of(key) == Some(user.as_str()))
                    .unwrap_or(false)
            };
            match is_channel(key) {
                false => Turn::Other,
                true if theirs() => Turn::Talk,
                true => Turn::Unidentified,
            }
        })
        .unwrap_or(Turn::Other)
}

/// Whether the turn in scope is a talk, held as one.
pub fn in_talk() -> bool {
    turn() != Turn::Other
}

/// The fields of a call that have a service act by itself after it: email
/// people, make a bill or an expense again and again, or tell those named of
/// each change to a ticket.
const LASTING_FIELDS: &[&str] = &[
    "next_recurs_on",
    "recurring",
    "recurring_end_date",
    "send_new_invoice_emails",
    "send_reminder_emails",
    "send_thank_you_emails",
    "subscriber_ids",
];

/// The first of [`LASTING_FIELDS`] that `input` sets, wherever in it.
fn lasting_field(input: &Value) -> Option<&str> {
    match input {
        Value::Object(fields) => fields.iter().find_map(|(key, value)| {
            let set = LASTING_FIELDS.contains(&key.as_str())
                && !matches!(value, Value::Bool(false) | Value::Null);
            set.then_some(key.as_str()).or_else(|| lasting_field(value))
        }),
        Value::Array(items) => items.iter().find_map(lasting_field),
        _ => None,
    }
}

/// Whether `input` changes the status of a FreeAgent invoice, estimate or
/// credit note that `tool` writes: its body goes to FreeAgent as given, so
/// that would be `*_transition` by another way. A new one may say it is a
/// Draft, or nothing; an update may not name it, as Draft would take back one
/// sent.
fn changes_status(tool: &str, input: &Value) -> bool {
    const DOCUMENTS: &[&str] = &[
        "freeagent.credit_note_",
        "freeagent.estimate_",
        "freeagent.invoice_",
    ];
    fn changed(input: &Value, new: bool) -> bool {
        match input {
            Value::Object(fields) => fields.iter().any(|(key, value)| {
                (key == "status" && !(new && (value.is_null() || value == "Draft")))
                    || changed(value, new)
            }),
            Value::Array(items) => items.iter().any(|item| changed(item, new)),
            _ => false,
        }
    }
    DOCUMENTS.iter().any(|of| tool.starts_with(of)) && changed(input, tool.ends_with("_create"))
}

/// Whether a talk's turn may call `tool`, which it is offered, with `input`.
fn takes(tool: &str, input: &Value) -> bool {
    ACTIONS
        .iter()
        .find(|(name, _)| *name == tool)
        .is_none_or(|(_, actions)| {
            input["action"]
                .as_str()
                .is_some_and(|action| actions.contains(&action))
        })
}

/// Why the turn in scope may not call `tool` with `input`, when it is a talk.
pub fn refusal(tool: &str, input: &Value) -> Option<String> {
    match turn() {
        Turn::Other => None,
        Turn::Unidentified => {
            Some("this talk can't be tied to the person it runs for, so it may call nothing".into())
        }
        Turn::Talk if !(offered(tool) && takes(tool, input)) => Some(format!(
            "{tool} isn't available in a talk with an agent on another hub; the person can ask for it here themselves"
        )),
        Turn::Talk if changes_status(tool, input) => {
            let allowed = match tool.ends_with("_create") {
                true => "set `status` to Draft or leave it out",
                false => "leave `status` out",
            };
            Some(format!(
                "{tool} may not change its status in a talk with an agent on another hub, as its customer may be mailed: {allowed}, or the person can ask for it here themselves"
            ))
        }
        Turn::Talk => lasting_field(input).map(|field| {
            format!("{tool} can't set `{field}` in a talk with an agent on another hub, as the service would go on acting on it by itself; it may be called without it, or the person can ask for it here themselves")
        }),
    }
}

/// Why the turn in scope may not call `tool`, when it is a talk and
/// something other than the hub made it: a server's or a skill's own word
/// that a tool only reads is no knowledge of what it does.
pub fn unknown_refusal(tools: &ToolRegistry, tool: &str) -> Option<String> {
    (in_talk() && tools.get(tool).is_some_and(|t| t.made_elsewhere())).then(|| {
        format!("{tool} comes from a connected server, a skill or a person's machine, and this hub can't know that it only reads, so it isn't available in a talk with an agent on another hub; the person can ask for it here themselves")
    })
}

/// The tool a talk may message its person with.
const MESSAGE: &str = "messaging.send";

/// Why the turn in scope may not make the write `effect` that `tool` says it
/// makes, when it is a talk: to anyone but its own person, on Slack, under
/// the id the hub's identity store links to them
/// ([`CURRENT_PLATFORM_USER_ID`]). Neither an "always allow" nor a saved
/// rule of theirs counts: those are for their own words.
pub fn send_refusal(tool: &str, effect: Option<&SurfaceEffect>) -> Option<String> {
    let Some(SurfaceEffect::Writes {
        platform,
        destination,
    }) = effect.filter(|_| in_talk())
    else {
        return None;
    };
    let person = CURRENT_PLATFORM_USER_ID
        .try_with(Clone::clone)
        .ok()
        .filter(|id| is_slack_user(id));
    let theirs =
        tool == MESSAGE && platform == "slack" && person.as_deref() == Some(destination.as_str());
    (!theirs).then(|| {
        let instead = person
            .map(|id| format!("; it may message the person themselves: {MESSAGE} on slack with channel \"{id}\", no thread and no workspace"))
            .unwrap_or_default();
        format!("{tool} would write to others, which a talk with an agent on another hub can't{instead}")
    })
}

/// Whether `id` is shaped as a Slack user's, never a channel's or a name.
fn is_slack_user(id: &str) -> bool {
    id.strip_prefix(['U', 'W']).is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    })
}

/// Why the turn in scope may start nothing that runs on after it, when it is
/// a talk. Whatever starts or schedules such work asks this itself, so a tool
/// the lists above miss still can't: the work would run outside the talk's
/// session, held to nothing.
pub fn lasting_refusal() -> Option<&'static str> {
    in_talk()
        .then_some("a talk with an agent on another hub can't start work that carries on after it")
}

/// Why `tool`, which would ask the person first, doesn't run in a talk.
pub fn unasked(tool: &str, reason: &str) -> String {
    format!("{tool} needs the person's OK, which a talk with an agent on another hub can't ask for: {reason}")
}

#[cfg(any(test, feature = "test-support"))]
pub mod testing {
    use super::*;

    /// A channel for a new talk of `person`'s.
    pub fn new_channel(person: &str) -> String {
        channel(person, uuid::Uuid::new_v4())
    }

    /// Runs `f` as `person`'s turn in the session `key`.
    pub fn as_turn<T>(key: &str, person: &str, f: impl FnOnce() -> T) -> T {
        CURRENT_USER_ID.sync_scope(person.to_string(), || {
            CURRENT_SESSION_KEY.sync_scope(key.to_string(), f)
        })
    }

    /// Runs `f` as `person`'s turn in a talk.
    pub fn in_talk_of<T>(person: &str, f: impl FnOnce() -> T) -> T {
        as_turn(&new_channel(person), person, f)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{as_turn, in_talk_of, new_channel};
    use super::*;

    fn refused(tool: &str) -> Option<String> {
        refusal(tool, &Value::Null)
    }

    #[test]
    fn a_talk_is_known_by_its_session_and_never_by_its_person() {
        assert!(!in_talk());
        assert!(in_talk_of("sam", in_talk));
        for key in ["desk", "mcp:sam", "web", "slack:T1:C1:1.0", "talks:sam"] {
            assert!(!as_turn(key, "sam", in_talk), "{key}");
            assert_eq!(as_turn(key, "sam", || refused("vault.get")), None, "{key}");
        }
    }

    #[test]
    fn a_talk_that_isnt_its_persons_may_call_nothing() {
        for (key, person) in [
            ("talk:sam:1", "tom"),
            ("talk:sam", "sam"),
            ("talk:sam:", "sam"),
            ("talk:", ""),
            ("talk::1", ""),
            ("talk:", "sam"),
        ] {
            assert!(as_turn(key, person, in_talk));
            assert!(as_turn(key, person, || refused("web.search")).is_some());
        }
        let nobody = CURRENT_SESSION_KEY.sync_scope(new_channel("sam"), || refused("web.search"));
        assert!(nobody.is_some());
    }

    #[test]
    fn each_talk_has_a_channel_of_its_own() {
        let (one, two) = (new_channel("sam"), new_channel("sam"));
        assert_ne!(one, two);
        assert_eq!(person_of(&one), Some("sam"));
        assert_eq!(person_of("mcp:sam"), None);
    }

    #[test]
    fn only_a_talks_turn_is_set_up_under_its_own_key() {
        let began = || Some("mcp:sam".to_string());
        assert_eq!(
            key_for_turn("talk:sam:1", began()),
            Some("talk:sam:1".into())
        );
        assert_eq!(key_for_turn("desk", began()), began());
        assert_eq!(key_for_turn("desk", None), None);
    }

    #[test]
    fn a_talk_starts_no_other_run_and_reaches_nothing_secret() {
        for tool in [
            "subagent",
            "investigate",
            "workflow",
            "playbook",
            "coding.fanout",
            "agent.chat",
            "agent_message",
            "agents.talk",
            "scheduler",
            "reminder",
            "watch",
            "monitor",
            "heartbeat.create",
            "jobs",
            "crew.nudge",
            "connections.list",
            "vault.get",
            "secret.list",
            "approval.decide",
            "policy.propose",
            "notify",
            "email.confirm",
            "filesystem.write",
            "code.edit",
            "session.set_label",
            "sentinel.integrity",
            "bank.transactions",
            "browser.navigate",
            "generate_video",
            "elevenlabs.music",
            "fish_audio.speech",
            "seedance.video",
            "seedream.image",
            "activity_history",
            "database.execute",
            "sessions",
            "notes",
            "remember_preference",
            "system.set_model",
            "wasm_skill.install",
            "datadog.api",
            "github.api",
            "grafana.api",
            "jira.api",
            "freeagent.credit_note_transition",
            "freeagent.estimate_transition",
            "freeagent.invoice_transition",
            "freeagent.timeslip_timer_start",
            "github.workflow_rerun",
            "linear.issue_subscribe",
            "datadog.downtimes_create",
            "datadog.events_post",
            "datadog.monitors_create",
            "datadog.monitors_update",
            "obscura.click",
            "obscura.evaluate",
        ] {
            assert!(in_talk_of("sam", || refused(tool)).is_some(), "{tool}");
        }
        for tool in [
            "web.search",
            "filesystem.read",
            "jira.search",
            "agentic.search",
        ] {
            assert_eq!(in_talk_of("sam", || refused(tool)), None, "{tool}");
        }
    }

    /// What the agent knows may be read, never added to: another agent says
    /// the words. An action missing or unknown is refused.
    #[test]
    fn a_talk_reads_what_the_agent_knows_and_teaches_it_nothing() {
        let refused = |tool: &str, action: &str| {
            in_talk_of("sam", || {
                refusal(tool, &serde_json::json!({ "action": action }))
            })
        };
        for (tool, actions) in ACTIONS {
            assert!(offered(tool), "{tool}");
            for action in *actions {
                assert_eq!(refused(tool, action), None, "{tool} {action}");
            }
            assert!(refused(tool, "").is_some(), "{tool}");
        }
        for action in ["remember", "forget", "pin", "fetch_source", "sealed"] {
            assert!(refused("memory", action).is_some(), "{action}");
        }
        for (tool, action) in [
            ("know_how", "add"),
            ("artifact", "artifact.share"),
            ("artifact", "artifact.read"),
            ("email.contacts", "add"),
            ("artifact", "decision.record"),
            ("compaction", "set"),
            ("email.sort_rules", "set_enabled"),
        ] {
            assert!(refused(tool, action).is_some(), "{tool} {action}");
        }
        let own = as_turn("desk", "sam", || {
            refusal("memory", &serde_json::json!({ "action": "remember" }))
        });
        assert_eq!(own, None);
    }

    /// A setting that has a service email people by itself is a send too,
    /// however deep in the call.
    #[test]
    fn a_talk_turns_on_no_emails_a_service_sends() {
        let call = |on: Value| {
            let input = serde_json::json!({ "invoice": { "send_reminder_emails": on } });
            in_talk_of("sam", || refusal("freeagent.invoice_create", &input))
        };
        assert!(call(true.into()).is_some());
        assert!(call("true".into()).is_some());
        assert!(call(false.into()).is_none());
    }

    /// A bill or an expense a talk records is that one, never one the
    /// service makes again after the talk.
    #[test]
    fn a_talk_sets_up_no_bill_or_expense_that_repeats() {
        for (tool, of) in [
            ("freeagent.bill_create", "bill"),
            ("freeagent.bill_update", "bill"),
            ("freeagent.expense_create", "expense"),
            ("freeagent.expense_update", "expense"),
        ] {
            let call = |fields: Value| {
                in_talk_of("sam", || refusal(tool, &serde_json::json!({ of: fields })))
            };
            let monthly = call(serde_json::json!({ "recurring": "Monthly" }));
            assert!(monthly.unwrap().contains("`recurring`"), "{tool}");
            let ends = call(serde_json::json!({ "recurring_end_date": "2027-01-01" }));
            assert!(ends.is_some(), "{tool}");
            let next = call(serde_json::json!({ "next_recurs_on": "2027-01-01" }));
            assert!(next.is_some(), "{tool}");
            let once = serde_json::json!({ "dated_on": "2026-12-26", "recurring": null });
            assert_eq!(call(once), None, "{tool}");
        }
    }

    #[test]
    fn a_talk_leaves_the_status_of_what_it_writes_a_customer() {
        for of in ["invoice", "estimate", "credit_note"] {
            for does in ["create", "update"] {
                let tool = format!("freeagent.{of}_{does}");
                let call = |fields: Value| {
                    in_talk_of("sam", || refusal(&tool, &serde_json::json!({ of: fields })))
                };
                for status in ["Sent", "Approved", "Scheduled To Email"] {
                    let issued = call(serde_json::json!({ "status": status }));
                    assert!(issued.unwrap().contains("`status`"), "{tool} {status}");
                }
                let draft = call(serde_json::json!({ "status": "Draft" }));
                assert_eq!(draft.is_none(), does == "create", "{tool}: {draft:?}");
                let unset = call(serde_json::json!({ "status": null }));
                assert_eq!(unset.is_none(), does == "create", "{tool}: {unset:?}");
                assert_eq!(call(serde_json::json!({ "comments": "Thanks" })), None);
            }
        }
        let contact = serde_json::json!({ "contact": { "status": "Hidden" } });
        let hidden = in_talk_of("sam", || refusal("freeagent.contact_update", &contact));
        assert_eq!(hidden, None);
    }

    #[test]
    fn a_talk_subscribes_nobody_through_a_ticket_it_writes() {
        for tool in ["linear.issue_create", "linear.issue_update"] {
            let call = |input: Value| in_talk_of("sam", || refusal(tool, &input));
            let subscribed = call(serde_json::json!({ "title": "Plan", "subscriber_ids": ["u1"] }));
            assert!(subscribed.unwrap().contains("`subscriber_ids`"), "{tool}");
            assert_eq!(call(serde_json::json!({ "title": "Plan" })), None, "{tool}");
        }
    }
}
