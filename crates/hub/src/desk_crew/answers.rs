//! What the person's answer to an item of their Needs you list does: the
//! one reading of it that answering, saying it to a boss and letting a phone
//! give it all go by.

use uuid::Uuid;
use workforce_desk::needs_you::approvals::Decided;
use workforce_desk::needs_you::NeedsKind;
use workforce_desk::open_item::{OpenItem, OpenKind};
use workforce_desk::preference::PrefState;

/// What an answer to an item does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Does {
    /// Decides a card's requests or a plan, or nothing.
    Decides(Decided),
    /// Goes to the session that waits on it.
    AnswersWait,
    /// Answers the question a session asked on its line.
    AnswersAsk(Uuid),
    /// Answers a plan-limit pause.
    Limits { raises: bool },
    /// Lets a boss's conversation past its limit.
    GoesOn,
    /// Moves the person's words to a channel, or leaves them.
    Moves,
    /// Answers a runaway stop.
    Runaway { resumes: bool },
    /// Answers whether a plan ends.
    Ends { ends: bool },
    /// Keeps or forgets a preference.
    Prefers(Uuid, PrefState),
    /// Goes to its boss, as their message.
    TellsBoss,
}

/// What `answer` to `item` does.
pub(super) fn does(item: &OpenItem, answer: &str) -> Does {
    let key = &item.dedupe_key;
    if let Some(decided) = Decided::of(key) {
        return Does::Decides(decided);
    }
    if super::waiting::is_waiting(key) {
        return Does::AnswersWait;
    }
    if let Some(ask) = item.line_message {
        return Does::AnswersAsk(ask);
    }
    if let Some(raises) = super::plan_limit::raises(item, answer) {
        return Does::Limits { raises };
    }
    if crate::boss::limit::go_on_of(key, &item.options, answer).is_some() {
        return Does::GoesOn;
    }
    if crate::boss::channels::move_card_of(key).is_some() {
        return Does::Moves;
    }
    if let Some(resumes) = super::runaway::resumes(item, answer) {
        return Does::Runaway { resumes };
    }
    if let Some((_, ends)) = super::plan::ending_answered(item, answer) {
        return Does::Ends { ends };
    }
    if let Some((pref, state)) = super::preferences::overrule_of(item, answer) {
        return Does::Prefers(pref, state);
    }
    // Each kind named: whoever adds one says here what answering it does.
    match (item.kind, item.needs) {
        (
            OpenKind::Ask
            | OpenKind::Confirm
            | OpenKind::Promise
            | OpenKind::Order
            | OpenKind::Todo,
            None
            | Some(
                NeedsKind::Decision
                | NeedsKind::Approval
                | NeedsKind::Followup
                | NeedsKind::Promise
                | NeedsKind::Stalled
                | NeedsKind::Email
                | NeedsKind::Message
                | NeedsKind::Invite
                | NeedsKind::Ticket,
            ),
        ) => Does::TellsBoss,
    }
}

/// Whether the person's `answer` to `item` is for its boss, or decides what
/// it asked: not a session's wait or question it goes to, nor what Desk
/// does itself.
pub(crate) fn goes_to_boss(item: &OpenItem, answer: &str) -> bool {
    matches!(does(item, answer), Does::TellsBoss | Does::Decides(_))
}
