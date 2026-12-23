//! What the person's phone may do with an item of their Needs you list
//! while it can sign nothing: read it, answer it in words, turn down what it
//! asks, put it off. An answer that would allow what can't be taken back, or
//! what can't be told, waits for Face ID or the computer.

use uuid::Uuid;
use workforce_desk::crew::NeedsAct;
use workforce_desk::model::Decision;
use workforce_desk::needs_you::approvals::{Decided, Verdict};
use workforce_desk::needs_you::choices_of;
use workforce_desk::open_item::OpenItem;
use workforce_desk::phone::PhoneRefused;

use super::CrewHub;

impl CrewHub {
    /// Whether their phone may do `act` with item `id`. One that isn't there
    /// is `act`'s own to say.
    pub(super) async fn phone_may(&self, id: Uuid, act: &NeedsAct) -> Result<(), PhoneRefused> {
        let said = match act {
            NeedsAct::Answer(answer) => Some(answer.as_str()),
            NeedsAct::Delegate => None,
            NeedsAct::Snooze(_)
            | NeedsAct::Wake
            | NeedsAct::Dismiss
            | NeedsAct::Done
            | NeedsAct::Undo => return Ok(()),
        };
        let item = self.desk.store().open_item(id).await.map_err(|e| {
            tracing::warn!(item = %id, error = %format!("{e:#}"), "an item a phone would answer couldn't be read");
            PhoneRefused::Unavailable
        })?;
        let Some(item) = item else {
            return Ok(());
        };
        // Its request is allowed or denied on its own card, never by words
        // to its boss.
        if let Some((session, approval)) = super::items::approval_of_key(&item.dedupe_key) {
            return self
                .desk
                .phone_may_decide(session, approval, Decision::Allow)
                .await
                .unwrap_or(Ok(()));
        }
        let answer = said.map(str::to_string).or_else(|| {
            choices_of(&item, self.acts_fully(&item.boss))
                .into_iter()
                .find(|c| c.suggested)
                .map(|c| c.label)
        });
        match answer {
            Some(answer) => self.phone_may_answer(&item, &answer),
            None => Ok(()),
        }
    }

    fn phone_may_answer(&self, item: &OpenItem, answer: &str) -> Result<(), PhoneRefused> {
        match Decided::of(&item.dedupe_key) {
            Some(decided)
                if matches!(
                    decided.verdict(answer),
                    None | Some(Verdict::Deny | Verdict::No)
                ) =>
            {
                Ok(())
            }
            Some(Decided::Plan(_)) => Err(PhoneRefused::NeedsFaceId),
            Some(Decided::Card(at)) => crate::desk_phones::approvals::undoable(
                &self.state.registry,
                &self.card_waiting(&at).unwrap_or_default(),
            ),
            None => {
                let acts = super::plan_limit::raises(item, answer)
                    || super::runaway::resumes(item, answer)
                    || crate::boss::limit::go_on_of(&item.dedupe_key, &item.options, answer)
                        .is_some()
                    || super::plan::ending_answered(item, answer).is_some_and(|(_, ends)| ends);
                match acts {
                    true => Err(PhoneRefused::NeedsFaceId),
                    false => Ok(()),
                }
            }
        }
    }
}
