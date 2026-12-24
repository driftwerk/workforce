use std::collections::{HashMap, HashSet};
use std::time::Duration;

use tokio::time::Instant;
use uuid::Uuid;
use workforce_desk::phone_store::Passes;
use workforce_phone_link::envelope::{FromComputer, Reason};
use workforce_phone_link::Who;

/// How many things are asked of the relay before its answers are waited for:
/// it reads no more of anything from a computer that has many unanswered.
const ASKS: usize = 16;
/// How long before what the relay didn't do is asked again.
const AGAIN: Duration = Duration::from_secs(60);
/// How long an answer is waited for before other things are asked. It still
/// counts when it comes, and until then the same isn't asked again.
const ANSWERED_WITHIN: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    Register,
    Remove,
}

/// What the relay knows of the phones' passes, and what it was asked.
pub(super) struct Held {
    passes: HashSet<Who>,
    asked: HashMap<Who, (Ask, Instant)>,
    failed: HashMap<Who, Instant>,
}

impl Held {
    pub(super) fn new(passes: Vec<Who>) -> Self {
        Self {
            passes: passes.into_iter().collect(),
            asked: HashMap::new(),
            failed: HashMap::new(),
        }
    }

    /// What to ask now for the relay to know what it should.
    pub(super) fn asks(&mut self, should: &Passes, now: Instant) -> Vec<FromComputer> {
        self.failed.retain(|_, at| now.duration_since(*at) < AGAIN);
        let waited_for = self
            .asked
            .values()
            .filter(|(_, at)| now.duration_since(*at) < ANSWERED_WITHIN)
            .count();
        let wanted: HashSet<Who> = should
            .wanted
            .iter()
            .map(|(id, _)| Who::Phone(*id))
            .collect();
        let removed = self
            .passes
            .iter()
            .filter(|who| matches!(who, Who::Phone(_)) && !wanted.contains(who))
            .map(|who| (*who, Ask::Remove, FromComputer::Remove { who: *who }));
        let missing = should.wanted.iter().filter_map(|(id, pass)| {
            let (phone, pass) = (*id, (*pass).into());
            let who = Who::Phone(phone);
            (!self.passes.contains(&who)).then_some((
                who,
                Ask::Register,
                FromComputer::Register { phone, pass },
            ))
        });
        let now_asked: Vec<_> = removed
            .chain(missing)
            .filter(|(who, ..)| !self.asked.contains_key(who) && !self.failed.contains_key(who))
            .take(ASKS.saturating_sub(waited_for))
            .collect();
        now_asked
            .into_iter()
            .map(|(who, ask, message)| {
                self.asked.insert(who, (ask, now));
                message
            })
            .collect()
    }

    /// Takes the relay's answer about `who`.
    pub(super) fn answered(&mut self, who: Who, done: Result<(), Reason>, now: Instant) {
        match (self.asked.remove(&who).map(|(ask, _)| ask), done) {
            (Some(Ask::Register), Ok(())) => {
                self.passes.insert(who);
            }
            (Some(Ask::Remove), Ok(())) => {
                self.passes.remove(&who);
            }
            (Some(ask), Err(reason)) => {
                tracing::warn!(
                    ?who,
                    ?ask,
                    ?reason,
                    "the relay didn't change a phone's pass"
                );
                self.failed.insert(who, now);
            }
            (None, _) => {}
        }
    }

    /// Whether the relay has no phone's pass, and was asked for nothing more.
    pub(super) fn none(&self) -> bool {
        self.asked.is_empty() && !self.passes.iter().any(|who| matches!(who, Who::Phone(_)))
    }

    /// The phones the relay has forgotten, of those it should have.
    pub(super) fn forgotten(&self, should: &Passes) -> Vec<Uuid> {
        should
            .over
            .iter()
            .copied()
            .filter(|id| {
                let who = Who::Phone(*id);
                !self.passes.contains(&who) && !self.asked.contains_key(&who)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wanting(ids: &[Uuid]) -> Passes {
        Passes {
            wanted: ids.iter().map(|id| (*id, [7; 32])).collect(),
            over: Vec::new(),
        }
    }

    fn who(message: &FromComputer) -> (Who, bool) {
        match message {
            FromComputer::Register { phone, .. } => (Who::Phone(*phone), true),
            FromComputer::Remove { who } => (*who, false),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn only_what_the_relay_lacks_or_shouldnt_have_is_asked_and_once() {
        let [kept, new, gone] = [(); 3].map(|()| Uuid::new_v4());
        let offer = Who::Offer(Uuid::new_v4());
        let mut held = Held::new(vec![Who::Phone(kept), Who::Phone(gone), offer]);
        let should = Passes {
            over: vec![gone],
            ..wanting(&[kept, new])
        };
        let now = Instant::now();
        let asked: Vec<_> = held.asks(&should, now).iter().map(who).collect();
        assert_eq!(
            asked,
            [(Who::Phone(gone), false), (Who::Phone(new), true)],
            "an offer isn't its business"
        );
        assert!(held.asks(&should, now).is_empty(), "both wait for answers");
        assert!(held.forgotten(&should).is_empty());

        held.answered(Who::Phone(gone), Ok(()), now);
        held.answered(Who::Phone(new), Err(Reason::Full), now);
        assert_eq!(held.forgotten(&should), [gone]);
        assert!(held.asks(&should, now).is_empty(), "not again at once");
        let later = held.asks(&should, now + AGAIN);
        assert_eq!(
            later.iter().map(who).collect::<Vec<_>>(),
            [(Who::Phone(new), true)]
        );
        held.answered(Who::Phone(new), Ok(()), now);
        assert!(held.asks(&should, now + AGAIN).is_empty());
    }

    #[tokio::test]
    async fn an_ask_answered_late_makes_room_and_still_counts() {
        let ids: Vec<Uuid> = (0..=ASKS).map(|_| Uuid::new_v4()).collect();
        let (mut held, now) = (Held::new(vec![Who::Phone(ids[0])]), Instant::now());
        let should = Passes {
            over: vec![ids[0]],
            ..wanting(&ids[1..])
        };
        assert_eq!(held.asks(&should, now).len(), ASKS);
        let late = now + ANSWERED_WITHIN;
        assert_eq!(
            held.asks(&should, late).len(),
            1,
            "the one that had no room"
        );
        assert!(held.asks(&should, late + AGAIN).is_empty());
        assert!(held.forgotten(&should).is_empty(), "nobody said it is");
        for id in &ids {
            held.answered(Who::Phone(*id), Ok(()), late + AGAIN);
        }
        assert_eq!(held.forgotten(&should), [ids[0]]);
        assert!(held.asks(&should, late + AGAIN).is_empty());
        let nobody = Passes::default();
        assert_eq!(held.asks(&nobody, late + AGAIN).len(), ASKS);
    }

    #[tokio::test]
    async fn many_are_asked_a_few_at_a_time() {
        let ids: Vec<Uuid> = (0..ASKS + 3).map(|_| Uuid::new_v4()).collect();
        let (mut held, should, now) = (Held::new(Vec::new()), wanting(&ids), Instant::now());
        let first = held.asks(&should, now);
        assert_eq!(first.len(), ASKS);
        assert!(held.asks(&should, now).is_empty());
        first
            .iter()
            .for_each(|message| held.answered(who(message).0, Ok(()), now));
        assert_eq!(held.asks(&should, now).len(), 3);
    }
}
