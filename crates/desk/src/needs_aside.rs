//! What a person set aside of what the Floor says needs them: kept by the
//! hub that lists it, so every Desk and phone of theirs leaves it out. It
//! holds while the need asks what it asked then, and is back by itself once
//! it asks anything else.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::floor::{Answer, Need, NeedKind};
use crate::needs_you::digest;
use crate::open_item::STALLED_KEY;

/// What a hub that keeps what was set aside says on its link.
pub const FEATURE: &str = "desk.needs.aside";

/// How long a mark is kept once nothing asks its need.
pub const KEPT: Duration = Duration::days(30);

/// Desk Memory's own needs are asked under one id and in the same words each
/// time: so long after it was set aside, one is asked again.
const MEMORY_KEY: &str = "memory:";
const MEMORY_LAPSES: Duration = Duration::days(7);

/// How long what isn't needed is shown with a way back.
const SHOWN: Duration = Duration::hours(24);

const REVISION_CHARS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// The person said so.
    NotNeeded,
    /// They answered it elsewhere, in a room.
    Answered,
}

impl Why {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotNeeded => "not_needed",
            Self::Answered => "answered",
        }
    }
}

/// That a need was set aside, as it asked then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    pub revision: String,
    /// Set aside as not needed, so shown a while with a way back.
    pub not_needed: bool,
    pub at: DateTime<Utc>,
}

/// A person's marks, by need.
pub type Marks = HashMap<String, Mark>;

/// How setting one need aside went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// It is aside, or already was.
    Aside,
    /// It asks something else now.
    Changed,
    /// Nothing asks it any more.
    Gone,
    /// It has to be decided.
    NotOffered,
}

impl Need {
    /// The need with its revision: of what it asks and how it is answered,
    /// and of when for a stalled session, whose next stall has the same id.
    pub fn revised(self) -> Self {
        let read = json!({
            "kind": self.kind,
            "ask": self.ask,
            "why": self.why,
            "options": self.options,
            "chose": self.chose,
            "answer": self.answer,
            "since": self.id.starts_with(STALLED_KEY).then_some(self.since),
        });
        let mut revision = digest(&read);
        revision.truncate(REVISION_CHARS);
        Self { revision, ..self }
    }

    /// Whether it can only be decided: an approval, wherever it is answered.
    fn decided_only(&self) -> bool {
        self.kind == NeedKind::Approval || matches!(self.answer, Answer::Decide { .. })
    }
}

/// How setting aside `id`, as the person saw it at `revision`, goes while
/// `open` is what needs them.
pub fn judge(open: &[Need], id: &str, revision: &str) -> Outcome {
    match open.iter().find(|n| n.id == id) {
        None => Outcome::Gone,
        Some(need) if need.decided_only() => Outcome::NotOffered,
        Some(need) if need.revision != revision => Outcome::Changed,
        Some(_) => Outcome::Aside,
    }
}

/// `needs` as `marks` leave them at `now`: those still listed, and those
/// lately set aside as not needed, to show with a way back.
pub fn part(needs: Vec<Need>, marks: &Marks, now: DateTime<Utc>) -> (Vec<Need>, Vec<Need>) {
    let holds = |need: &Need| {
        marks.get(&need.id).filter(|mark| {
            !need.decided_only()
                && mark.revision == need.revision
                && !(need.id.starts_with(MEMORY_KEY) && now - mark.at >= MEMORY_LAPSES)
        })
    };
    let (aside, listed): (Vec<_>, Vec<_>) = needs.into_iter().partition(|n| holds(n).is_some());
    let shown = aside
        .into_iter()
        .filter(|n| holds(n).is_some_and(|mark| mark.not_needed && now - mark.at < SHOWN))
        .collect();
    (listed, shown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crew::PartyKind;
    use crate::floor::{DecideRef, Place, Who};

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-26T10:00:00Z")
            .unwrap()
            .to_utc()
    }

    fn need(id: &str, ask: &str) -> Need {
        Need::new(
            id,
            NeedKind::Question,
            Who {
                kind: PartyKind::Agent,
                id: "scout".into(),
                name: "Scout".into(),
                engine: None,
            },
            ask,
            now(),
            Place::DM,
            Answer::Reply,
        )
    }

    fn marked(need: &Need, not_needed: bool, ago: Duration) -> (String, Mark) {
        let mark = Mark {
            revision: need.revision.clone(),
            not_needed,
            at: now() - ago,
        };
        (need.id.clone(), mark)
    }

    fn ids(needs: &[Need]) -> Vec<&str> {
        needs.iter().map(|n| n.id.as_str()).collect()
    }

    #[test]
    fn a_need_asks_something_else_once_its_words_or_answers_change() {
        let asked = need("question:1", "Ship it?");
        let was = asked.clone().revised().revision;
        assert_eq!(was.len(), REVISION_CHARS);
        let decide = Answer::Decide {
            at: DecideRef::Plan {
                plan: uuid::Uuid::nil(),
                revision: 1,
            },
        };
        for other in [
            need("question:1", "Ship it today?"),
            Need {
                kind: NeedKind::Approval,
                ..asked.clone()
            },
            Need {
                why: Some("The tests pass.".into()),
                ..asked.clone()
            },
            Need {
                options: Some(vec!["Yes".into()]),
                ..asked.clone()
            },
            Need {
                chose: Some("Wait".into()),
                ..asked.clone()
            },
            Need {
                answer: decide,
                ..asked.clone()
            },
        ] {
            assert_ne!(other.clone().revised().revision, was, "{other:?}");
        }
        let later = now() + Duration::minutes(5);
        let moved = Need {
            who: Who {
                name: "Scout at Acme".into(),
                ..asked.who.clone()
            },
            group: Some("acme".into()),
            since: later,
            ..asked
        };
        assert_eq!(moved.revised().revision, was, "it asks the same");

        let stalled = need("stalled:1", "It has said nothing since.");
        let again = Need {
            since: later,
            ..stalled.clone()
        };
        assert_ne!(stalled.revised().revision, again.revised().revision);
    }

    #[test]
    fn what_was_set_aside_leaves_the_list_until_it_asks_something_else() {
        let (a, b, c, d) = (
            need("question:a", "Ship it?").revised(),
            need("question:b", "Which one?").revised(),
            need("question:c", "Blue?").revised(),
            need("question:d", "Red?").revised(),
        );
        let hour = Duration::hours(1);
        let marks = Marks::from([
            marked(&a, true, hour),
            marked(&b, false, hour),
            marked(&c, true, Duration::hours(24)),
        ]);
        let needs = vec![a.clone(), b.clone(), c.clone(), d];
        let (listed, shown) = part(needs, &marks, now());
        assert_eq!(ids(&listed), ["question:d"]);
        assert_eq!(
            ids(&shown),
            ["question:a"],
            "what was answered has no way back to show, and a day is enough"
        );

        let reworded = need("question:a", "Ship it today?").revised();
        let (listed, shown) = part(vec![reworded, b, c], &marks, now());
        assert_eq!((ids(&listed), shown.len()), (vec!["question:a"], 0));
    }

    #[test]
    fn what_must_be_decided_is_never_aside() {
        let plan = Need {
            answer: Answer::Decide {
                at: DecideRef::Plan {
                    plan: uuid::Uuid::nil(),
                    revision: 1,
                },
            },
            ..need("plan:1", "Run it?")
        };
        let in_terminal = Need {
            kind: NeedKind::Approval,
            answer: Answer::Terminal,
            ..need("wait:1:a", "Run git push?")
        };
        for need in [plan, in_terminal].map(Need::revised) {
            assert_eq!(
                judge(std::slice::from_ref(&need), &need.id, &need.revision),
                Outcome::NotOffered
            );
            let marks = Marks::from([marked(&need, true, Duration::zero())]);
            let (listed, shown) = part(vec![need.clone()], &marks, now());
            assert_eq!((ids(&listed), shown.len()), (vec![need.id.as_str()], 0));
        }
    }

    #[test]
    fn a_question_its_terminal_answers_can_be_set_aside() {
        let asked = Need {
            answer: Answer::Terminal,
            options: Some(vec!["Blue".into(), "Red".into()]),
            ..need("wait:1:q", "Which colour?")
        }
        .revised();
        assert_eq!(
            judge(std::slice::from_ref(&asked), &asked.id, &asked.revision),
            Outcome::Aside
        );
        let marks = Marks::from([marked(&asked, true, Duration::zero())]);
        assert_eq!(ids(&part(vec![asked], &marks, now()).1), ["wait:1:q"]);
    }

    #[test]
    fn each_need_says_how_setting_it_aside_goes() {
        let asked = need("question:1", "Ship it?").revised();
        let open = [asked.clone()];
        for (id, revision, outcome) in [
            ("question:1", asked.revision.as_str(), Outcome::Aside),
            ("question:1", "older", Outcome::Changed),
            ("question:2", asked.revision.as_str(), Outcome::Gone),
        ] {
            assert_eq!(judge(&open, id, revision), outcome);
        }
        for (outcome, said) in [
            (Outcome::Aside, "aside"),
            (Outcome::Changed, "changed"),
            (Outcome::Gone, "gone"),
            (Outcome::NotOffered, "not_offered"),
        ] {
            assert_eq!(json!(outcome), said);
        }
        for why in [Why::NotNeeded, Why::Answered] {
            assert_eq!(json!(why), why.as_str(), "kept as it is said");
        }
    }

    #[test]
    fn desk_memory_is_out_of_room_again_a_week_after_it_was_set_aside() {
        let memory = need("memory:disk", "Desk Memory is full.").revised();
        let after = |ago| {
            let marks = Marks::from([marked(&memory, false, ago)]);
            part(vec![memory.clone()], &marks, now()).0.len()
        };
        let week = Duration::days(7);
        assert_eq!((after(week - Duration::hours(1)), after(week)), (0, 1));
    }
}
