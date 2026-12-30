//! A conversing boss's call on a session on one of the person's machines
//! that its level or switches leave to the person (DW-868 §5.3): a card in
//! Desk here, never a suggestion on the machine the person may not look
//! at. Accepting it relays the call as the person's own decision, at Act
//! with each switch it needs on; the machine's grant still caps it there,
//! and what the machine doesn't do fails the accept in words.

use serde_json::{json, Value};
use workforce_common::oversight::{Act, Level, TakeOn};
use workforce_desk::crew::{self, Kind, Suggestion, SuggestionState};

use super::super::actions::only_desk_warns;
use super::super::served::{Ceiling, ServedStatus};
use super::super::tools::Bound;
use super::super::CrewHub;
use crate::boss::store::Conversation;

/// The key a machine's card keeps the machine its call goes to under.
const MACHINE: &str = "machine";

/// A machine call kept on a card.
struct Carded<'a> {
    tool: &'a str,
    machine: &'a str,
    grant: &'a str,
    input: &'a Value,
}

impl<'a> Carded<'a> {
    fn of(action: &'a Value) -> Option<Self> {
        Some(Self {
            tool: action["tool"].as_str()?,
            machine: action[MACHINE].as_str()?,
            grant: action["grant"].as_str()?,
            input: action
                .get("input")
                .filter(|i| i["session_id"].is_string())?,
        })
    }

    /// Its session, as the boss names it: `<machine>/<id>`.
    fn session(&self) -> &str {
        self.input["session_id"].as_str().unwrap_or_default()
    }

    /// What it does, in the card's words.
    fn said(&self) -> String {
        let session = self.session();
        let words = |key: &str| crew::clip(self.input[key].as_str().unwrap_or_default(), 300);
        match self.tool {
            "crew.nudge" if self.input["reply_to"].is_string() => {
                format!("Answer {session}'s question: {}", words("message"))
            }
            "crew.nudge" => format!("Tell {session}: {}", words("message")),
            "crew.ask_session" => format!("Ask {session}: {}", words("question")),
            "crew.approve" => format!("Allow {session}'s request {}", words("approval_id")),
            "crew.deny" => format!("Deny {session}'s request {}", words("approval_id")),
            "crew.stop" => format!("Stop {session}"),
            "crew.interrupt" => format!("Interrupt {session}'s turn"),
            "crew.resume" => format!("Resume {session}"),
            "crew.restart" => format!("Restart {session}"),
            "crew.release" => format!("Let the person run {session} on their own"),
            tool => format!("{} on {session}", on_machine(tool)),
        }
    }
}

/// What the machine call `tool` does, as a card's words begin.
fn on_machine(tool: &str) -> String {
    workforce_desk::update_write::capitalised(super::plainly(tool))
}

/// What a machine call's card is about: its session, as the boss names it.
pub(super) fn about(action: &Value) -> Option<String> {
    Carded::of(action).map(|c| format!("session:{}", c.session()))
}

/// The ceiling a call the person accepted is relayed at: Act, with every
/// switch a machine call needs on, the boss's others as they are.
fn accepted(act: Act, take_on: TakeOn) -> Ceiling {
    Ceiling {
        level: Level::Act,
        act: Act {
            nudge: true,
            resume_restart: true,
            read_only_approvals: true,
            interrupt: true,
            message_terminal_sessions: true,
            answer_sessions: true,
            ..act
        },
        take_on,
    }
}

impl CrewHub {
    /// A card for the person of `tool` with `input` to `machine`'s session
    /// under `grant`, made by the boss `b` of conversation `c`, `why` it is
    /// theirs: its answer comes back to that conversation.
    pub(super) async fn machine_card(
        &self,
        b: &Bound,
        tool: &str,
        machine: &str,
        grant: &str,
        input: &Value,
        why: &str,
        c: &Conversation,
    ) -> Result<Value, String> {
        let mut kept = input.clone();
        kept["session_id"] = json!(format!(
            "{machine}/{}",
            input["session_id"].as_str().unwrap_or_default()
        ));
        let action = json!({
            "tool": tool,
            "input": kept,
            MACHINE: machine,
            "grant": grant,
            crate::boss::tools::CONVERSATION: c.id,
        });
        let text = Carded::of(&action).map_or_else(
            || format!("{} on {machine}", on_machine(tool)),
            |c| c.said(),
        );
        // What it does there is never one Desk warns of here.
        only_desk_warns(false, &text)?;
        let card = Suggestion {
            id: crew::new_id(),
            at: crew::now(),
            text,
            action,
            state: SuggestionState::Open,
            subject: None,
            agent_id: b.service.agent_id.as_str().to_string(),
        };
        self.desk.store().put_suggestion(&card).await.map_err(|e| {
            tracing::warn!(error = %e, "saving a machine call's card failed");
            "Not done: the card could not be saved; tell the person what you'd do.".to_string()
        })?;
        let mut by = self.by_bound(b, why);
        by.suggestion_id = Some(card.id.clone());
        self.desk
            .note(by.event(Kind::Suggested, None, format!("suggested: {}", card.text)));
        Ok(self.carded(&b.service, c, &card, why).await)
    }

    /// Does what the person accepted on `s`, when it is a machine call's
    /// card: relayed as theirs. None for any other card.
    pub(crate) async fn accept_machine(&self, s: &Suggestion) -> Option<Result<(), String>> {
        let c = Carded::of(&s.action)?;
        let Some((_, o)) = self.overseer_named(&s.agent_id) else {
            return Some(Err(
                "Its boss no longer oversees the crew here, so it can't reach that machine.".into(),
            ));
        };
        let mut input = c.input.clone();
        if let Some((_, id)) = super::super::relay::machine_session(c.session()) {
            input["session_id"] = json!(id.to_string());
        }
        input["reason"] = json!(format!(
            "{} (the person accepted it in Desk)",
            c.input["reason"]
                .as_str()
                .unwrap_or("Its boss suggested it")
        ));
        let ceiling = accepted(o.act, o.work.take_on);
        // An allow the person accepted is compared with the same jobs.
        let (input, unheld) = match self
            .with_jobs_held(&s.agent_id, c.machine, c.grant, c.tool, input, &ceiling)
            .await
        {
            Ok(sent) => sent,
            Err(why) => return Some(Err(why)),
        };
        let answer = self
            .relay(c.machine, c.grant, c.tool, input, &s.agent_id, &ceiling)
            .await;
        Some(match answer {
            Ok(a) if a.status == ServedStatus::Ok => Ok(()),
            Ok(a) if a.status == ServedStatus::Suggested => Err(format!(
                "{}'s own grant leaves this to you there: do it on {} itself.",
                c.machine, c.machine
            )),
            Ok(a) => Err(
                super::super::relay::older(c.machine, c.tool, &a).unwrap_or_else(|| {
                    let why = format!(
                        "{} didn't do it: {}",
                        c.machine,
                        a.body["error"].as_str().unwrap_or("it refused")
                    );
                    match unheld {
                        true => super::super::assignments::unheld(c.machine, &why),
                        false => why,
                    }
                }),
            ),
            Err(why) => Err(why),
        })
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    #[test]
    fn a_machine_cards_words_say_what_it_does_and_to_which_session() {
        let id = Uuid::new_v4();
        let card = |tool: &str, input: Value| {
            let action = json!({"tool": tool, "input": input, MACHINE: "devbox", "grant": "acme"});
            Carded::of(&action).map(|c| c.said())
        };
        assert_eq!(
            card(
                "crew.nudge",
                json!({"session_id": format!("devbox/{id}"), "message": "Rebase on main."})
            ),
            Some(format!("Tell devbox/{id}: Rebase on main."))
        );
        assert_eq!(
            card(
                "crew.nudge",
                json!({"session_id": format!("devbox/{id}"), "message": "Yes.", "reply_to": Uuid::new_v4()})
            ),
            Some(format!("Answer devbox/{id}'s question: Yes."))
        );
        assert_eq!(
            card("crew.stop", json!({"session_id": format!("devbox/{id}")})),
            Some(format!("Stop devbox/{id}"))
        );
        assert_eq!(
            card(
                "crew.set_mode",
                json!({"session_id": format!("devbox/{id}")})
            ),
            Some(format!("Change a session's mode on devbox/{id}")),
            "never a call's own name"
        );
        assert_eq!(
            Carded::of(&json!({"tool": "crew.stop", "input": {}})).map(|c| c.said()),
            None,
            "a card that names no machine is none of these"
        );
    }

    #[test]
    fn a_call_the_person_accepted_goes_at_act_with_what_a_machine_call_needs() {
        let off = Act {
            nudge: false,
            resume_restart: false,
            read_only_approvals: false,
            hand_out_work: false,
            interrupt: false,
            message_agents: false,
            message_terminal_sessions: false,
            answer_sessions: false,
            hand_off: false,
            set_mode: false,
        };
        let c = accepted(off, TakeOn::default());
        assert_eq!(c.level, Level::Act);
        assert!(c.act.nudge && c.act.answer_sessions && c.act.interrupt && c.act.resume_restart);
        assert!(
            !c.act.hand_out_work && !c.act.set_mode && !c.act.message_agents,
            "nothing a machine call doesn't need"
        );
    }
}
