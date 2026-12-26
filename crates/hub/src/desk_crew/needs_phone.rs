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
use workforce_desk::phone::{Phone, PhoneRefused};
use workforce_desk::{DeskError, LineError, LineSender, LineWorded, Words};

use super::answers::{does, Does};
use super::CrewHub;

impl CrewHub {
    /// Whether `phone` may do `act` with item `id`. One that isn't there is
    /// `act`'s own to say.
    pub(super) async fn phone_may(
        &self,
        phone: &Phone,
        id: Uuid,
        act: &NeedsAct,
    ) -> Result<(), PhoneRefused> {
        let said = match act {
            NeedsAct::Answer(answer) => Some(answer.as_str()),
            NeedsAct::Delegate => None,
            NeedsAct::Snooze(_)
            | NeedsAct::Wake
            | NeedsAct::Dismiss
            | NeedsAct::Done
            | NeedsAct::Undo => return Ok(()),
        };
        let item = self
            .desk
            .store()
            .open_item(id)
            .await
            .map_err(|e| unread(id, &e))?;
        let Some(item) = item else {
            return Ok(());
        };
        // Its request is decided on its own card: words to its boss allow it
        // only as the phone could there.
        if let Some((session, approval)) = super::items::approval_of_key(&item.dedupe_key) {
            let decision = match said {
                Some(answer) if refuses(answer) => Decision::Deny,
                _ => Decision::Allow,
            };
            return self
                .desk
                .phone_may_decide(session, approval, decision, None)
                .await
                .map_or(Ok(()), |may| may.map(drop));
        }
        let answer = said.map(str::to_string).or_else(|| {
            choices_of(&item, self.acts_fully(&item.boss))
                .into_iter()
                .find(|c| c.suggested)
                .map(|c| c.label)
        });
        match answer {
            Some(answer) => self.phone_may_answer(phone, &item, &answer).await,
            None => Ok(()),
        }
    }

    /// The person, giving `answer` to `item`.
    pub(super) fn person_answering(&self, item: &OpenItem, answer: &str) -> LineWorded {
        LineSender::Person.offered(self.offers(item, answer))
    }

    /// Whether `item` offers `answer`.
    fn offers(&self, item: &OpenItem, answer: &str) -> bool {
        choices_of(item, self.acts_fully(&item.boss))
            .iter()
            .any(|c| c.label == answer)
    }

    async fn phone_may_answer(
        &self,
        phone: &Phone,
        item: &OpenItem,
        answer: &str,
    ) -> Result<(), PhoneRefused> {
        let answered = |ask| Words::Answered {
            ask,
            text: answer,
            offered: self.offers(item, answer),
        };
        match does(item, answer) {
            Does::Decides(decided) => match (decided.verdict(answer), decided) {
                (None | Some(Verdict::Deny | Verdict::No), _) => Ok(()),
                (Some(_), Decided::Plan(_) | Decided::Talk(_) | Decided::Draft(_)) => {
                    Err(PhoneRefused::NeedsFaceId)
                }
                (Some(_), Decided::Card(at)) => crate::desk_phones::approvals::undoable(
                    &self.state.registry,
                    &self.card_waiting(&at).unwrap_or_default(),
                ),
            },
            Does::AnswersWait => match (item.line_message, super::waiting::waits_in(item)) {
                (Some(ask), _) => self.phone_may_say(phone, answered(ask)).await,
                (None, Some(s)) => self.phone_may_say(phone, Words::To(s, answer)).await,
                (None, None) => Ok(()),
            },
            Does::AnswersAsk(ask) => self.phone_may_say(phone, answered(ask)).await,
            Does::Limits { raises: true }
            | Does::GoesOn
            | Does::Runaway { resumes: true }
            | Does::Ends { ends: true } => Err(PhoneRefused::NeedsFaceId),
            // What Desk may do unasked is set at the computer.
            Does::Prefers(..) => Err(PhoneRefused::NotAllowed),
            Does::Limits { raises: false }
            | Does::Runaway { resumes: false }
            | Does::Ends { ends: false }
            | Does::Moves
            // What its boss may do on it is judged as it acts
            // ([`super::phone_words`]).
            | Does::TellsBoss => Ok(()),
        }
    }

    async fn phone_may_say(&self, phone: &Phone, saying: Words<'_>) -> Result<(), PhoneRefused> {
        match self.desk.line_as_said(saying).await {
            Ok(Some(m)) => phone.may_send(&m).await,
            // Nothing takes it: `act` says so.
            Ok(None) | Err(LineError::Desk(DeskError::NotFound)) => Ok(()),
            Err(e) => {
                tracing::warn!(error = %e, "what a phone's answer would send couldn't be read");
                Err(PhoneRefused::Unavailable)
            }
        }
    }
}

fn unread(item: Uuid, e: &eyre::Report) -> PhoneRefused {
    tracing::warn!(%item, error = %format!("{e:#}"), "an item a phone would answer couldn't be read");
    PhoneRefused::Unavailable
}

/// Whether `answer` to a request plainly turns it down.
fn refuses(answer: &str) -> bool {
    let answer = answer.trim().trim_end_matches('.');
    ["deny", "no"]
        .iter()
        .any(|no| answer.eq_ignore_ascii_case(no))
}
