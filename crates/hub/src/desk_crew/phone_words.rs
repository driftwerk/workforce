//! What a boss may do in a turn that holds words from the person's phone.
//! A phone that may not run things could otherwise have a boss do it: while
//! one's words are in its turn, a boss starts and runs nothing, and allows
//! only what that phone could itself. Judged as each call is made, by what
//! the phone may do then; a phone that may run things holds a boss to
//! nothing.
//!
//! A turn's phone is known by the notices it was given
//! ([`crate::boss::store::BossStore::phones_in`]) for a boss that runs as
//! one conversation, and by its session for one that runs in turns of its
//! own.

use std::collections::HashSet;

use serde_json::Value;
use uuid::Uuid;
use workforce_agent::runner::CURRENT_SESSION_ID;
use workforce_common::oversight::Runtime;
use workforce_common::session::{MessageRole, Session};
use workforce_desk::model::Decision;
use workforce_desk::phone::{self, PhoneRefused};

use super::conversing::{route, Call};
use super::deliver::phone_of;
use super::tools::only_looks;
use super::CrewHub;
use crate::approvals::resume::APPROVAL_DIRECTIVE;
use crate::desk_computer::block_on;
use crate::turn_loop::carry_on::continues;

/// Why such a turn's call isn't made, for the boss to pass on.
const MAY_NOT_RUN: &str = "Not done: this turn answers words from the person's phone, and that phone isn't allowed to start or run work, so you aren't for it, now or in a later turn. Tell them so plainly: they can do it in Desk on their computer, or let the phone run work in Desk's Settings, Phones. You can still read, answer them, pass plain words to a session, interrupt one, and turn a request down.";
/// Why such a turn's approval isn't given.
const MAY_NOT_ALLOW: &str = "Not allowed: this turn answers words from the person's phone, and that phone may allow only what Desk knows is safe, once. Leave the request waiting and tell them plainly: they can allow it in Desk on their computer.";

/// What a boss's call does, as far as a phone's words may have it done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Doing {
    /// Reads, says, interrupts or turns down.
    Harmless,
    /// Allows a session's request, once.
    Allows {
        session: Uuid,
        approval: Uuid,
    },
    Runs,
}

/// What the call of `tool` with `input` does, for a boss of `runtime`.
/// Whatever isn't known to be harmless runs things.
fn doing(runtime: Runtime, tool: &str, input: &Value) -> Doing {
    let called = tool.replace('.', "_");
    let own = (runtime == Runtime::Conversation)
        .then(|| {
            crate::boss::tools::NAMES
                .into_iter()
                .find(|name| name.replace('.', "_") == called)
        })
        .flatten();
    let action = input["action"].as_str().map(str::trim).unwrap_or_default();
    match own {
        Some(crate::boss::work::NAME) => harmless(["list", "done", "drop"].contains(&action)),
        Some(crate::boss::channels::NAME) => harmless(["list", "read"].contains(&action)),
        Some(name) => match route(name, input) {
            // Its own refusal says what is wrong with it.
            Err(_)
            | Ok(
                Call::Read(..)
                | Call::Sessions { .. }
                | Call::Tell { .. }
                | Call::Roundup(_)
                | Call::React { .. },
            ) => Doing::Harmless,
            Ok(Call::Own(tool, input) | Call::Act(tool, input)) => crew_doing(tool, &input),
        },
        None => crew_doing(tool, input),
    }
}

const fn harmless(is: bool) -> Doing {
    match is {
        true => Doing::Harmless,
        false => Doing::Runs,
    }
}

fn crew_doing(tool: &str, input: &Value) -> Doing {
    let id = |key: &str| {
        input[key]
            .as_str()
            .and_then(|s| s.trim().parse::<Uuid>().ok())
    };
    let given = |key: &str| input[key].as_str().is_some_and(|s| !s.trim().is_empty());
    match tool.replace('.', "_").as_str() {
        "crew_approve" if input["always"].as_bool() != Some(true) => {
            match (id("session_id"), id("approval_id")) {
                (Some(session), Some(approval)) => Doing::Allows { session, approval },
                _ => Doing::Runs,
            }
        }
        "crew_deny" | "crew_interrupt" | "crew_escalate" | "crew_ask_person"
        | "crew_close_item" => Doing::Harmless,
        // Words the phone could send a session itself; never work for an
        // agent.
        "crew_nudge" | "crew_ask_session" => harmless(given("session_id") && !given("agent_id")),
        _ => harmless(only_looks(tool, input)),
    }
}

/// The phone whose words the turn `session` is on answers, by the person's
/// message that began it: what a turn picked up again after a restart is
/// known by.
fn phone_asked(session: &Session) -> Option<Uuid> {
    session
        .messages
        .iter()
        .rev()
        .filter(|m| m.role == MessageRole::User)
        .find(|m| !continues(&m.content) && !m.content.starts_with(APPROVAL_DIRECTIVE))
        .and_then(|m| phone_of(m.external_id.as_deref()?))
}

impl CrewHub {
    /// Whether phone `id` may run things now; an error says why that isn't
    /// known, or why it may do nothing at all.
    pub(crate) async fn phone_runs(&self, id: Uuid) -> Result<bool, PhoneRefused> {
        let holds = crate::desk_phones::holds(&self.state);
        phone::allowed(&self.desk, id, &holds)
            .await
            .map(|a| a.may_run)
    }

    /// Why the boss `agent` may not call `tool` with `input` in the turn in
    /// scope, when that turn holds words from a phone that may not have it
    /// done. None for every other call.
    pub(crate) fn phone_withholds(&self, agent: &str, tool: &str, input: &Value) -> Option<String> {
        let (service, oversight) = self.overseer_named(agent)?;
        let doing = doing(oversight.runtime, tool, input);
        if doing == Doing::Harmless {
            return None;
        }
        let session = CURRENT_SESSION_ID.try_with(String::clone).ok()?;
        let mut phones: HashSet<Uuid> = HashSet::new();
        phones.extend(
            self.phone_turns
                .lock()
                .get(&session)
                .map(|(phone, _)| *phone),
        );
        if oversight.runtime != Runtime::Conversation && phones.is_empty() {
            match service.sessions.get(&session) {
                Ok(kept) => phones.extend(kept.as_ref().and_then(phone_asked)),
                Err(e) => return Some(unread(agent, &e)),
            }
        }
        let conversation = (oversight.runtime == Runtime::Conversation)
            .then(|| session.parse::<Uuid>().ok())
            .flatten();
        if let (Some(id), Some(bosses)) = (conversation, self.bosses()) {
            match block_on(bosses.store.phones_in(id)) {
                Ok(given) => phones.extend(given),
                Err(e) => return Some(unread(agent, &e)),
            }
        }
        if phones.is_empty() {
            return None;
        }
        let held = block_on(async { Ok(self.held_to(&phones, doing).await) });
        held.unwrap_or_else(|e| Some(unread(agent, &e)))
    }

    /// Why words from `phones` may not have `doing` done.
    async fn held_to(&self, phones: &HashSet<Uuid>, doing: Doing) -> Option<String> {
        let mut limited = false;
        for id in phones {
            limited |= self.phone_runs(*id).await != Ok(true);
        }
        if !limited {
            return None;
        }
        let Doing::Allows { session, approval } = doing else {
            return Some(MAY_NOT_RUN.into());
        };
        let may = self
            .desk
            .phone_may_decide(session, approval, Decision::Allow)
            .await;
        match may {
            // One that no longer waits is the approval's own to say.
            Ok(Ok(())) | Err(_) => None,
            Ok(Err(_)) => Some(MAY_NOT_ALLOW.into()),
        }
    }
}

fn unread(agent: &str, e: &eyre::Report) -> String {
    tracing::warn!(%agent, error = %format!("{e:#}"), "whether a boss's turn holds a phone's words couldn't be read");
    "Not done: Desk couldn't check whose words this turn answers just now. Try again in a moment."
        .into()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn whatever_isnt_known_to_be_harmless_runs_things() {
        let (session, approval) = (Uuid::new_v4(), Uuid::new_v4());
        let s = json!(session);
        let allow = |tool: &str| match tool {
            "crew.decide" => {
                json!({ "decision": "allow", "session_id": session, "approval_id": approval })
            }
            _ => json!({ "session_id": session, "approval_id": approval }),
        };
        for (runtime, tool, input, expected) in [
            (
                Runtime::Conversation,
                "crew.sessions",
                json!({}),
                Doing::Harmless,
            ),
            (
                Runtime::Conversation,
                "crew_read",
                json!({ "session_id": s }),
                Doing::Harmless,
            ),
            (
                Runtime::Conversation,
                "crew.tell_person",
                json!({ "text": "ok" }),
                Doing::Harmless,
            ),
            (
                Runtime::Conversation,
                "crew.ask_person",
                json!({ "question": "?" }),
                Doing::Harmless,
            ),
            (
                Runtime::Conversation,
                "crew.send",
                json!({ "session_id": s, "message": "m" }),
                Doing::Harmless,
            ),
            (
                Runtime::Conversation,
                "crew.send",
                json!({ "agent_id": "a", "message": "m" }),
                Doing::Runs,
            ),
            (
                Runtime::Conversation,
                "crew.start",
                json!({ "folder": "/x", "goal": "g" }),
                Doing::Runs,
            ),
            (
                Runtime::Conversation,
                "crew.control",
                json!({ "action": "interrupt", "session_id": s }),
                Doing::Harmless,
            ),
            (
                Runtime::Conversation,
                "crew.control",
                json!({ "action": "resume", "session_id": s }),
                Doing::Runs,
            ),
            (
                Runtime::Conversation,
                "crew.control",
                json!({ "action": "restart", "session_id": s }),
                Doing::Runs,
            ),
            (
                Runtime::Conversation,
                "crew.control",
                json!({ "action": "set_mode", "session_id": s }),
                Doing::Runs,
            ),
            (
                Runtime::Conversation,
                "crew.decide",
                allow("crew.decide"),
                Doing::Allows { session, approval },
            ),
            (
                Runtime::Conversation,
                "crew.decide",
                json!({ "decision": "allow", "session_id": s, "approval_id": approval, "always": true }),
                Doing::Runs,
            ),
            (
                Runtime::Conversation,
                "crew.decide",
                json!({ "decision": "deny", "session_id": s }),
                Doing::Harmless,
            ),
            (
                Runtime::Conversation,
                "crew.machines",
                json!({ "action": "list" }),
                Doing::Harmless,
            ),
            (
                Runtime::Conversation,
                "crew.machines",
                json!({ "action": "run", "command": "ls" }),
                Doing::Runs,
            ),
            (
                Runtime::Conversation,
                "crew.plan",
                json!({ "action": "propose" }),
                Doing::Runs,
            ),
            (
                Runtime::Conversation,
                "crew.work",
                json!({ "action": "add" }),
                Doing::Runs,
            ),
            (
                Runtime::Conversation,
                "crew.work",
                json!({ "action": "list" }),
                Doing::Harmless,
            ),
            (
                Runtime::Conversation,
                "crew.channel",
                json!({ "action": "hand" }),
                Doing::Runs,
            ),
            (
                Runtime::Conversation,
                "crew.channel",
                json!({ "action": "read" }),
                Doing::Harmless,
            ),
            (
                Runtime::Classic,
                "crew.overview",
                json!({}),
                Doing::Harmless,
            ),
            (
                Runtime::Classic,
                "crew_ask_person",
                json!({ "question": "?" }),
                Doing::Harmless,
            ),
            (
                Runtime::Classic,
                "crew_ask_session",
                json!({ "session_id": s }),
                Doing::Harmless,
            ),
            (
                Runtime::Classic,
                "crew.nudge",
                json!({ "session_id": s, "agent_id": "a" }),
                Doing::Runs,
            ),
            (
                Runtime::Classic,
                "crew_approve",
                allow("crew.approve"),
                Doing::Allows { session, approval },
            ),
            (
                Runtime::Classic,
                "crew.approve",
                json!({ "session_id": s }),
                Doing::Runs,
            ),
            (
                Runtime::Classic,
                "crew.start_session",
                json!({}),
                Doing::Runs,
            ),
            (Runtime::Classic, "crew.assign", json!({}), Doing::Runs),
            (
                Runtime::Classic,
                "exec.run",
                json!({ "command": "ls" }),
                Doing::Runs,
            ),
            (Runtime::Classic, "none.such", json!({}), Doing::Runs),
        ] {
            assert_eq!(doing(runtime, tool, &input), expected, "{tool} {input}");
        }
    }
}
