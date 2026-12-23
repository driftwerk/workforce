//! A skill's tool-grant ask in the person's Needs you list (DW-1057): the
//! routed approval [`crate::approvals::grant`] raises, as an item of the
//! boss its agent answers to, offering the card's own answers. Answered
//! there, it is decided as the person on the routed approval; decided
//! anywhere, the item closes.

use workforce_core::policy::PermissionChoice;
use workforce_desk::crew::clip;
use workforce_desk::needs_you::NeedsKind;
use workforce_desk::open_item::{AskLayout, ClosedBy, NewItem, OpenItem, OpenKind, QUESTION_CHARS};

use super::CrewHub;
use crate::approvals::decide::{decide, DecideError, Decided, Decider};
use crate::approvals::grant::{Ask, ALLOW, EVERYONE, NO};
use crate::approvals::store::PendingApproval;
use crate::serve::AgentService;

const KEY: &str = "skill-grant:";

/// The key of the item that asks grant request `request_id`.
fn key_of(request_id: &str) -> String {
    format!("{KEY}{request_id}")
}

/// The grant request an item keyed `key` asks, when it asks one.
pub(super) fn request_of(key: &str) -> Option<&str> {
    key.strip_prefix(KEY).filter(|id| !id.is_empty())
}

/// The choice `answer` makes on a grant ask's item `item`: none when it
/// isn't one, or the answer isn't one of its buttons.
pub(super) fn choice_of(item: &OpenItem, answer: &str) -> Option<PermissionChoice> {
    request_of(&item.dedupe_key)?;
    let offered = item
        .options
        .iter()
        .map(|o| o.trim())
        .find(|o| o.eq_ignore_ascii_case(answer.trim()))?;
    [
        (ALLOW, PermissionChoice::AllowOnce),
        (EVERYONE, PermissionChoice::AllowAlways),
        (NO, PermissionChoice::DenyOnce),
    ]
    .into_iter()
    .find_map(|(label, choice)| label.eq_ignore_ascii_case(offered).then_some(choice))
}

/// The item `row`, a grant ask of `ask` made by `agent`, opens for the boss
/// `boss`: its answers the card's, for everyone only when `everyone`.
fn item_of(boss: &str, agent: &str, row: &PendingApproval, ask: &Ask, everyone: bool) -> NewItem {
    let text = std::iter::once(ask.question(agent))
        .chain(ask.lines())
        .collect::<Vec<_>>()
        .join("\n");
    let mut new = NewItem::ask(boss, OpenKind::Ask, None, &text);
    new.dedupe_key = key_of(&row.request_id);
    new.needs = Some(NeedsKind::Approval);
    new.source = Some(agent.to_string());
    new.options = [ALLOW, NO]
        .into_iter()
        .chain(everyone.then_some(EVERYONE))
        .map(str::to_string)
        .collect();
    new.cant_decide = Some("Only the person allows a helper to use its tools.".into());
    new.layout = AskLayout {
        question: Some(clip(&ask.headline(agent), QUESTION_CHARS)),
        ..AskLayout::default()
    };
    new
}

impl CrewHub {
    /// `row`, the grant ask of `ask` that `agent`'s agent made of `person`,
    /// as an item of their Needs you list, when this Desk is theirs and the
    /// agent answers to a boss here.
    pub(crate) async fn grant_asked(
        &self,
        agent: &AgentService,
        person: &str,
        row: &PendingApproval,
        ask: &Ask,
        everyone: bool,
    ) {
        let Some((boss, _)) = self.answers_to(agent.agent_id.as_str()) else {
            return;
        };
        if self.person(Some(&*boss)).as_deref() != Some(person) {
            return;
        }
        let new = item_of(
            boss.agent_id.as_str(),
            &super::name_of(agent),
            row,
            ask,
            everyone,
        );
        if let Err(e) = self.desk.store().item_open(&new).await {
            tracing::warn!(request = %row.request_id, error = %format!("{e:#}"), "a skill's grant ask didn't reach Needs you: it is still on its card");
            return;
        }
        self.show_asks().await;
        self.needs_moved().await;
    }

    /// Grant request `request_id` was decided by the person, or ran out
    /// (not `decided`), `why`: its item closes.
    pub(crate) async fn grant_settled(&self, request_id: &str, decided: bool, why: &str) {
        let by = match decided {
            true => ClosedBy::Person,
            false => ClosedBy::Lapsed,
        };
        match self
            .desk
            .store()
            .item_close_of_key(&key_of(request_id), by, why)
            .await
        {
            Ok(closed) if closed.is_empty() => {}
            Ok(_) => {
                self.show_asks().await;
                self.needs_moved().await;
            }
            Err(e) => {
                tracing::warn!(request = %request_id, error = %format!("{e:#}"), "a decided grant ask's item didn't close")
            }
        }
    }

    /// What the person's `answer` to `closed`, a grant ask's item, does: it
    /// decides the routed approval as them. None when it isn't one, or the
    /// answer isn't one of its buttons. One that couldn't be decided opens
    /// again, saying why.
    pub(super) async fn grant_answer(
        &self,
        closed: &OpenItem,
        answer: &str,
    ) -> Option<Result<String, String>> {
        let choice = choice_of(closed, answer)?;
        let request = request_of(&closed.dedupe_key)?;
        let person = self
            .overseer_named(&closed.boss)
            .and_then(|(boss, _)| self.person(Some(&*boss)));
        let decided = match &person {
            Some(person) => {
                decide(
                    &self.state.registry,
                    request,
                    Decider::Person(person),
                    choice,
                )
                .await
            }
            None => Err(DecideError::NotAnApprover),
        };
        let refused = match decided {
            Ok(Decided::Resolved(_)) => {
                return Some(Ok(match choice.is_allow() {
                    true => "Allowed.".into(),
                    false => "Left as it is.".into(),
                }))
            }
            Ok(Decided::AlreadyResolved(_)) => return Some(Ok("It was already decided.".into())),
            Err(DecideError::NotOffered(why)) => why.to_string(),
            Err(DecideError::NotAnApprover | DecideError::Unknown) => {
                "This ask isn't yours to answer any more.".to_string()
            }
            Err(DecideError::Failed(e)) => {
                tracing::warn!(request = %request, error = %format!("{e:#}"), "a grant ask answered in Needs you wasn't decided");
                "It couldn't be decided just now; try again.".to_string()
            }
        };
        if let Err(e) = self.desk.store().item_reopen(closed.id).await {
            tracing::warn!(item = %closed.id, error = %format!("{e:#}"), "a grant ask whose answer didn't take wasn't opened again");
        }
        Some(Err(refused))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask() -> Ask {
        Ask {
            skill: "pr-board".into(),
            contract: "c1".into(),
            description: "Reads pull requests from GitHub".into(),
            tools: vec![],
            hosts: vec![],
            reach: "yours".into(),
        }
    }

    #[test]
    fn a_grant_asks_item_offers_the_cards_answers() {
        let row = crate::approvals::store::pending_fixture("r1");
        let plain = item_of("desk", "Desk", &row, &ask(), false);
        assert_eq!(plain.dedupe_key, "skill-grant:r1");
        assert_eq!(plain.options, [ALLOW, NO]);
        assert_eq!(plain.needs, Some(NeedsKind::Approval));
        assert_eq!(
            plain.layout.question.as_deref(),
            Some("Allow Desk’s helper pr-board to use its tools?")
        );
        assert!(plain
            .text
            .starts_with("Desk made a helper, pr-board, that reads pull requests from GitHub."));
        let admin = item_of("desk", "Desk", &row, &ask(), true);
        assert_eq!(admin.options, [ALLOW, NO, EVERYONE]);
    }

    #[test]
    fn only_its_buttons_answer_it() {
        let mut item =
            crate::desk_crew::plan_limit::tests::ask("skill-grant:r1", &[ALLOW, NO, EVERYONE]);
        assert_eq!(choice_of(&item, "allow"), Some(PermissionChoice::AllowOnce));
        assert_eq!(
            choice_of(&item, " Allow for everyone "),
            Some(PermissionChoice::AllowAlways)
        );
        assert_eq!(choice_of(&item, "No"), Some(PermissionChoice::DenyOnce));
        assert_eq!(choice_of(&item, "maybe later"), None);
        item.dedupe_key = "ask:none:which fix".into();
        assert_eq!(choice_of(&item, "Allow"), None);
        assert_eq!(request_of("skill-grant:"), None);
    }
}
