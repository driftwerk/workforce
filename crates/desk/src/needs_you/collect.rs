//! What a source the hub reads found for the person's Needs you list
//! (DW-972 §5.1, §5.3–5.4): each thing that asks something of them, as
//! the item it opens, and each open item whose thing is over, as how it
//! closes.

use std::collections::BTreeMap;

use uuid::Uuid;

use super::NeedsKind;
use crate::crew::{clip, one_line};
use crate::open_item::{AskLayout, ClosedBy, NewItem, OpenKind, OUTSIDE_WHY, QUESTION_CHARS};

/// The most characters of what a found thing says that its item keeps.
pub const WHAT_CHARS: usize = 600;

/// One answer a found thing offers, with what happens if it is picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub label: &'static str,
    pub then: &'static str,
}

/// One thing that asks something of the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Its key, of its source's family (`email:…`).
    pub key: String,
    pub kind: NeedsKind,
    /// Its one line: a mail's subject, who wrote a message and where.
    pub title: String,
    /// What it says, in short.
    pub what: String,
    /// Who it is from, in words: "Email from Ann Lee".
    pub source: String,
    pub offers: &'static [Offer],
    /// The session it is about, when it waits on one.
    pub session: Option<Uuid>,
}

impl Found {
    /// The item it opens for `boss`.
    pub fn item(&self, boss: &str) -> NewItem {
        let what = self.what.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut new = NewItem::ask(boss, OpenKind::Ask, self.session, &clip(&what, WHAT_CHARS));
        new.dedupe_key = self.key.clone();
        new.needs = Some(self.kind);
        new.source = Some(self.source.clone());
        new.options = self.offers.iter().map(|o| o.label.to_string()).collect();
        new.option_notes = self
            .offers
            .iter()
            .map(|o| (o.label.to_string(), o.then.to_string()))
            .collect::<BTreeMap<_, _>>();
        new.layout = AskLayout {
            question: Some(one_line(&self.title, QUESTION_CHARS)),
            ..AskLayout::default()
        };
        new
    }
}

/// How an open item's thing ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum How {
    /// The person did it themselves, away from Desk: "you replied."
    Outside(String),
    /// It ended without them: "the event was cancelled."
    Gone(String),
}

impl How {
    /// Who closes its item, and why, in words.
    pub fn closing(&self) -> (ClosedBy, String) {
        match self {
            Self::Outside(words) => (ClosedBy::Person, format!("{OUTSIDE_WHY}{words}")),
            Self::Gone(words) => (ClosedBy::Lapsed, words.clone()),
        }
    }
}

/// An open item whose thing is over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled {
    pub item: Uuid,
    pub how: How,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::needs_you::{needs_item, NeedsState};
    use crate::open_item::OpenState;

    const OFFERS: &[Offer] = &[
        Offer {
            label: "Draft a reply",
            then: "Desk drafts one for you to send.",
        },
        Offer {
            label: "I'll handle it myself",
            then: "Desk leaves it to you.",
        },
    ];

    fn found() -> Found {
        Found {
            key: "email:work:7:42".into(),
            kind: NeedsKind::Email,
            title: "Can you sign the lease by Friday?".into(),
            what: "Hi, the landlord needs\nyour signature by Friday.".into(),
            source: "Email from Ann Lee".into(),
            offers: OFFERS,
            session: None,
        }
    }

    #[test]
    fn a_found_thing_opens_an_item_of_its_kind_with_its_offers() {
        let new = found().item("desk");
        assert_eq!(new.dedupe_key, "email:work:7:42");
        assert_eq!(NeedsKind::of(&new), Some(NeedsKind::Email));
        assert_eq!(new.source.as_deref(), Some("Email from Ann Lee"));
        assert_eq!(
            new.layout.question.as_deref(),
            Some("Can you sign the lease by Friday?")
        );
        assert_eq!(new.text, "Hi, the landlord needs your signature by Friday.");
        assert_eq!(new.options, ["Draft a reply", "I'll handle it myself"]);
        assert_eq!(
            new.option_notes.get("Draft a reply").map(String::as_str),
            Some("Desk drafts one for you to send.")
        );
        assert!(new.said);
    }

    #[test]
    fn what_the_person_did_reads_as_done_and_what_ended_as_settled_without_them() {
        let now = chrono::Utc::now();
        let shown = |how: How| {
            let (by, why) = how.closing();
            let mut item = crate::needs_you::test_item(Some(NeedsKind::Email));
            item.state = OpenState::Closed;
            item.closed_by = Some(by);
            item.closed_why = Some(why);
            item.closed_at = Some(now);
            needs_item(&item, false, now).unwrap()
        };
        let replied = shown(How::Outside("you replied.".into()));
        assert_eq!((replied.state, replied.undo), (NeedsState::Done, false));
        let cancelled = shown(How::Gone("The event was cancelled.".into()));
        assert_eq!(
            (cancelled.state, cancelled.result.as_deref()),
            (NeedsState::Resolved, Some("The event was cancelled."))
        );
    }
}
