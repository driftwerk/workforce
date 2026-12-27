//! What an agent may do in a turn that holds words from the person's phone.
//! A phone that may not run things could otherwise have an agent do it:
//! while one's words are in its turn, an agent starts and runs nothing, and
//! allows only what that phone could itself. Judged as each call is made, by
//! what the phone may do then; a phone that may run things holds an agent to
//! nothing.
//!
//! A turn's phones are known by what it was given, for a boss that runs as
//! one conversation, and for one that runs in turns of its own by the
//! message it began on and those it took in since: kept in memory where the
//! turn runs, so a call of a turn no phone spoke in reads nothing.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde_json::Value;
use uuid::Uuid;
use workforce_agent::runner::CURRENT_SESSION_ID;
use workforce_common::oversight::Runtime;
use workforce_common::session::{MessageRole, Session};
use workforce_desk::model::{Decision, Request};
use workforce_desk::phone::{self, speaker, PhoneRefused};

use super::conversing::{route, Call};
use super::deliver::{phone_of, Phoned};
use super::tools::only_looks;
use super::CrewHub;
use crate::approvals::resume::APPROVAL_DIRECTIVE;
use crate::boss::closing::BossTurn;
use crate::boss::store::{BossStore, Conversation, Notice};
use crate::boss::{inbox, newer_word};
use crate::desk_computer::block_on;
use crate::serve::AgentService;
use crate::turn_loop::carry_on::continues;

/// Why such a turn's call isn't made, for the boss to pass on.
const MAY_NOT_RUN: &str = "Not done: this turn answers words from the person's phone, and that phone isn't allowed to start or run work, so you don't for it: not what it asked, whichever turn you are in. Work they asked for at their computer goes on as before. Tell them so plainly: they can ask for it in Desk on their computer, or let the phone run work in Desk's Settings, Phones. You can still read, answer them, pass plain words to a session, interrupt one, and turn a request down.";
/// Why such a turn's approval isn't given.
const MAY_NOT_ALLOW: &str = "Not allowed: this turn answers words from the person's phone, and that phone may allow only what Desk knows is safe, once. Leave the request waiting and tell them plainly: they can allow it in Desk on their computer.";

/// Why a call isn't made while Desk can't read what holds it.
const CANT_CHECK: &str = "Not done yet: Desk couldn't check just now whether the person's phone, whose words this turn answers, may have this done. Try again in a moment.";

/// What an agent's call does, as far as a phone's words may have it done.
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

/// What the call of `tool` with `input` does, for an agent of `runtime`.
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
        // Its retired actions are refused, changing nothing.
        Some(crate::boss::channels::NAME) => harmless(
            [
                "read", "list", "open", "hand", "take", "close", "promote", "move",
            ]
            .contains(&action),
        ),
        Some(crate::boss::helpers::NAME) => harmless(["list", "stop"].contains(&action)),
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

/// The phone whose words the turn of `session` running at `at` answered, by
/// the message that began it; a pass of the hub's that carries a request on
/// answers what the request did.
pub(crate) fn phone_asked(session: &Session, at: DateTime<Utc>) -> Option<Uuid> {
    session
        .messages
        .iter()
        .rev()
        .filter(|m| m.role == MessageRole::User && m.timestamp <= at)
        .find_map(|m| {
            let phone = m.external_id.as_deref().and_then(phone_of);
            (phone.is_some() || !continues(&m.content)).then_some(phone)
        })
        .flatten()
}

/// Holds the turn of `session` on `message`, its message kept there, to the
/// phone whose words it goes on with, for as long as what this gives lives:
/// a turn picked up again after a restart, or once an approval was decided.
/// None for a turn held to a phone already.
pub(crate) fn picked_up(
    service: &AgentService,
    session: &Session,
    message: &str,
) -> Option<Phoned> {
    if !continues(message) && !message.starts_with(APPROVAL_DIRECTIVE) {
        return None;
    }
    let phone = phone_asked(session, Utc::now())?;
    let (crew, _) = super::for_agent(service)?;
    Phoned::mark_unknown(&crew.phone_turns, &session.id, phone)
}

/// The turns of bosses that run as one conversation, by its session, while
/// each runs.
pub(super) type BossTurns = Mutex<HashMap<String, Arc<BossTurn>>>;

/// A boss's turn, known by its session for as long as this lives.
pub(crate) struct Running(Arc<BossTurns>, String, Arc<BossTurn>);

impl Drop for Running {
    fn drop(&mut self) {
        let mut turns = self.0.lock();
        if turns.get(&self.1).is_some_and(|t| Arc::ptr_eq(t, &self.2)) {
            turns.remove(&self.1);
        }
    }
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

    /// Of `phones`, those that may not run things now, or that Desk can't
    /// tell of.
    pub(crate) async fn limited(&self, phones: HashSet<Uuid>) -> HashSet<Uuid> {
        let mut limited = HashSet::new();
        for id in phones {
            if self.phone_runs(id).await != Ok(true) {
                limited.insert(id);
            }
        }
        limited
    }

    /// [`Self::limited`] from synchronous code; all of them when they can't
    /// be looked at from there.
    pub(super) fn limited_now(&self, phones: HashSet<Uuid>) -> HashSet<Uuid> {
        if phones.is_empty() {
            return phones;
        }
        block_on(async { Ok(self.limited(phones.clone()).await) }).unwrap_or(phones)
    }

    /// Whether whoever speaks may run things now: the person at their
    /// computer, or a phone of theirs that may.
    pub(super) fn speaker_runs(&self) -> bool {
        self.limited_now(speaker().into_iter().collect()).is_empty()
    }

    /// The person's words bearing on an action on `about` that the turn of
    /// `c` running hadn't seen when its call began ([`newer_word::unseen`]),
    /// given to it now. A phone's that may not run things wait for a turn of
    /// their own, and the turn on them leaves the rest to the next.
    pub(super) async fn newer_words(
        &self,
        store: &dyn BossStore,
        c: &Conversation,
        since: DateTime<Utc>,
        about: &[String],
    ) -> eyre::Result<Option<Vec<Notice>>> {
        let unseen = newer_word::unseen(store, c.id, since, about).await?;
        let turn = self.boss_turns.lock().get(&c.id.to_string()).cloned();
        let on = turn.as_ref().map(|t| t.phones()).unwrap_or_default();
        let limited = self
            .limited(inbox::phones(&unseen).union(&on).copied().collect())
            .await;
        let words = inbox::alike(&unseen, &on, &limited);
        if words.is_empty() {
            return Ok(None);
        }
        if let Some(turn) = &turn {
            turn.hears_beside(&words);
        }
        newer_word::heard(store, c.id, &words).await?;
        if let Some(turn) = turn {
            turn.spoken_from(&words);
        }
        Ok(Some(words))
    }

    /// `turn` runs in conversation `id`, while what this gives lives.
    pub(crate) fn running_turn(&self, id: Uuid, turn: &Arc<BossTurn>) -> Running {
        let (session, turn) = (id.to_string(), Arc::clone(turn));
        self.boss_turns
            .lock()
            .insert(session.clone(), Arc::clone(&turn));
        Running(Arc::clone(&self.boss_turns), session, turn)
    }

    /// Why the agent `agent` may not call `tool` with `input` in the turn in
    /// scope, when that turn holds words from a phone that may not have it
    /// done. None for every other call.
    pub(crate) fn phone_withholds(&self, agent: &str, tool: &str, input: &Value) -> Option<String> {
        self.phone_lets(agent, |runtime| doing(runtime, tool, input))
            .err()
    }

    /// The request `approval` of `session` as it was judged, when the boss
    /// `agent` allows it in a turn held to a phone that may allow only what
    /// Desk judges safe: that is all its Allow is for. Why not, when it may
    /// not.
    pub(super) fn phone_judged(
        &self,
        agent: &str,
        session: Uuid,
        approval: Uuid,
    ) -> Result<Option<Request>, String> {
        self.phone_lets(agent, |_| Doing::Allows { session, approval })
    }

    /// Whether the phones whose words the turn in scope of `agent` holds may
    /// have it do what `doing` says, and the request they were judged on, if
    /// one was.
    fn phone_lets(
        &self,
        agent: &str,
        doing: impl FnOnce(Runtime) -> Doing,
    ) -> Result<Option<Request>, String> {
        let Some(service) = self.service(agent) else {
            return Ok(None);
        };
        let oversight = self.oversight_of(&service);
        let runtime = match oversight.enabled {
            true => oversight.runtime,
            false => Runtime::Classic,
        };
        let doing = doing(runtime);
        if doing == Doing::Harmless {
            return Ok(None);
        }
        let Ok(session) = CURRENT_SESSION_ID.try_with(String::clone) else {
            return Ok(None);
        };
        let mut phones: HashSet<Uuid> = HashSet::new();
        phones.extend(
            self.phone_turns
                .lock()
                .get(&session)
                .map(|(phone, _)| *phone),
        );
        let joined = service.live_turns.follow_ups(&session);
        phones.extend(joined.iter().filter_map(|mark| phone_of(mark)));
        let running = self.boss_turns.lock().get(&session).cloned();
        match (running, runtime) {
            (Some(turn), _) => phones.extend(turn.phones()),
            // Not a turn its runner runs here: what it was given says.
            (None, Runtime::Conversation) => {
                let given = session.parse::<Uuid>().ok().zip(self.bosses());
                match given.map(|(id, bosses)| block_on(bosses.store.phones_in(id))) {
                    Some(Ok(given)) => phones.extend(given),
                    Some(Err(e)) => return Err(unread(agent, &e)),
                    None => {}
                }
            }
            (None, Runtime::Classic) => {}
        }
        if phones.is_empty() {
            return Ok(None);
        }
        let lets = block_on(async { Ok(self.words_let(&phones, doing).await) });
        lets.unwrap_or_else(|e| Err(unread(agent, &e)))
    }

    /// Whether words from `phones` may have `doing` done, and the request
    /// that was judged, if one was.
    async fn words_let(
        &self,
        phones: &HashSet<Uuid>,
        doing: Doing,
    ) -> Result<Option<Request>, String> {
        let (mut limited, mut unknown) = (false, false);
        for id in phones {
            match self.phone_runs(*id).await {
                Ok(true) => {}
                Err(PhoneRefused::Unavailable) => unknown = true,
                Ok(false) | Err(_) => limited = true,
            }
        }
        if !limited {
            return match unknown {
                true => Err(CANT_CHECK.into()),
                false => Ok(None),
            };
        }
        let Doing::Allows { session, approval } = doing else {
            return Err(MAY_NOT_RUN.into());
        };
        let may = self
            .desk
            .phone_may_decide(session, approval, Decision::Allow, None)
            .await;
        match may {
            Ok(Ok(judged)) => Ok(judged),
            // One that no longer waits is the approval's own to say.
            Err(_) => Ok(None),
            Ok(Err(PhoneRefused::Unavailable)) => Err(CANT_CHECK.into()),
            Ok(Err(_)) => Err(MAY_NOT_ALLOW.into()),
        }
    }
}

fn unread(agent: &str, e: &eyre::Report) -> String {
    tracing::warn!(%agent, error = %format!("{e:#}"), "whether an agent's turn holds a phone's words couldn't be read");
    CANT_CHECK.into()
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
                json!({ "action": "tell" }),
                Doing::Runs,
            ),
            (
                Runtime::Conversation,
                "crew.channel",
                json!({ "action": "hand" }),
                Doing::Harmless,
            ),
            (
                Runtime::Conversation,
                "crew.channel",
                json!({ "action": "read" }),
                Doing::Harmless,
            ),
            (
                Runtime::Conversation,
                "crew.helper",
                json!({ "action": "start" }),
                Doing::Runs,
            ),
            (
                Runtime::Conversation,
                "crew.helper",
                json!({ "action": "stop" }),
                Doing::Harmless,
            ),
            (
                Runtime::Conversation,
                "crew.helper",
                json!({ "action": "tell" }),
                Doing::Runs,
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
