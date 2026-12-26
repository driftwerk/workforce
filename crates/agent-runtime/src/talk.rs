//! A talk: a turn an agent here takes for a person because an agent on
//! another hub, speaking for them, asked it (DW-1252). It runs as the person
//! with a member's powers at most, asks nobody anything, and starts nothing
//! that outlives it.
//!
//! What holds is read from the turn's session key, never from who the person
//! is, so their other conversations keep all their powers while a talk runs,
//! and a turn resumed on the session is held as the first was.

use crate::runner::{CURRENT_SESSION_KEY, CURRENT_USER_ID};

/// The prefix of a talk's channel, `talk:<person>:<its own id>`.
pub const CHANNEL_PREFIX: &str = "talk:";

/// A channel for a new talk of `person`'s. Each has its own, as a person has
/// one open session on a channel: on a shared one, a second talk would close
/// the first and be given what the first says next.
pub fn new_channel(person: &str) -> String {
    format!("{CHANNEL_PREFIX}{person}:{}", uuid::Uuid::new_v4())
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
    "slack.connect",
    "slack.disconnect",
    "slack.user_token_clear",
    "slack.user_token_set",
    "spotify.setup",
    "system.add_account",
    "system.add_llm_token",
    "system.remove_account",
    "system.remove_llm_token",
    // Act on the person's Desk and devices.
    "chrome.*",
    "crew.*",
    "desk.*",
    "desk_work.*",
    "node_invoke",
    "pairing.*",
    // Leave something running: a job, an environment, an index pass, a rule
    // or a feed that refreshes by itself.
    "dashboard.*",
    "email.rules",
    "email.sort_rule_save",
    "env.*",
    "jobs",
    "knowledge.index",
    "knowledge.refresh_index",
    "library.*",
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

/// Why the turn in scope may not call `tool`, when it is a talk.
pub fn refusal(tool: &str) -> Option<String> {
    match turn() {
        Turn::Other => None,
        Turn::Unidentified => {
            Some("this talk can't be tied to the person it runs for, so it may call nothing".into())
        }
        Turn::Talk => (!offered(tool)).then(|| {
            format!("{tool} isn't available in a talk with an agent on another hub; the person can ask for it here themselves")
        }),
    }
}

/// Why `tool`, which would ask the person first, doesn't run in a talk.
pub fn unasked(tool: &str, reason: &str) -> String {
    format!("{tool} needs the person's OK, which a talk with an agent on another hub can't ask for: {reason}")
}

#[cfg(any(test, feature = "test-support"))]
pub mod testing {
    use super::*;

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
    use super::testing::{as_turn, in_talk_of};
    use super::*;

    #[test]
    fn a_talk_is_known_by_its_session_and_never_by_its_person() {
        assert!(!in_talk());
        assert!(in_talk_of("sam", in_talk));
        for key in ["desk", "mcp:sam", "web", "slack:T1:C1:1.0", "talks:sam"] {
            assert!(!as_turn(key, "sam", in_talk), "{key}");
            assert_eq!(as_turn(key, "sam", || refusal("vault.get")), None, "{key}");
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
            assert!(as_turn(key, person, || refusal("web.search")).is_some());
        }
        let nobody = CURRENT_SESSION_KEY.sync_scope(new_channel("sam"), || refusal("web.search"));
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
        ] {
            assert!(in_talk_of("sam", || refusal(tool)).is_some(), "{tool}");
        }
        for tool in ["web.search", "memory", "jira.search", "agentic.search"] {
            assert_eq!(in_talk_of("sam", || refusal(tool)), None, "{tool}");
        }
    }
}
