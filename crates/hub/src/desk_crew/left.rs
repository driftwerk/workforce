//! What a boss leaves to the person about one of its sessions, said in its
//! DM. Its words are made where the DM is: here for this hub's own boss,
//! and on the Mac for the home's own boss of a machine's sessions, which
//! the machine tells only these fields ([`super::relayed_decide`]).

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The request something left is about, for a boss on the Mac that runs as
/// one conversation to be told of it, and to decide it still. A Mac older
/// than this reads past it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Of {
    pub session: Uuid,
    pub approval: Uuid,
    /// Why its decision call made no decision, when one failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
    /// The person was told the same of another request still open, so only
    /// the boss is told of this one.
    #[serde(default)]
    pub told: bool,
    /// Only its session's terminal asks it now, where no answer from Desk
    /// reaches it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminal: bool,
}

/// Why a request waits that Desk held for its boss, and let go: it waited as
/// long as Desk holds one, or was left to the person where they answer.
pub(crate) const GONE: &str =
    "Desk no longer holds it, and only its session's terminal asks it now";

/// Why a request waits that its session's terminal asked from the start.
pub(crate) const ASKS_THERE: &str =
    "it asks in its own terminal, where no answer from Desk reaches it";

/// How a request ends its reason that Desk couldn't bring back.
pub(crate) const NEEDS_THERE: &str = "it needs you in its terminal";

/// What brings a request only its session's terminal asks back to Desk, for
/// a boss Desk doesn't clear that dialog for (one relayed from its home).
pub(crate) const CLEARS_IT: &str = "interrupt its session, which clears that dialog, then tell it \
    to run the call again: it asks in Desk again";

impl Of {
    fn with_text(self, f: impl Fn(String) -> String) -> Self {
        Self {
            failed: self.failed.map(f),
            ..self
        }
    }
}

/// One thing a boss leaves to the person, of the session `session` (as the
/// person knows it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Left {
    /// It asks the person `ask`, which only they can answer.
    Asks { session: String, ask: String },
    /// Its question `ask` wasn't answered, as `why`: in its terminal when
    /// only that answers it.
    Unanswered {
        session: String,
        ask: String,
        why: String,
        terminal: bool,
    },
    /// The boss answered `ask`, and Desk refused it as `why`.
    AnswerRefused {
        session: String,
        ask: String,
        why: String,
    },
    /// Its plan `plan` waits on the person, who is asked `ask`.
    PlanAsks {
        session: String,
        plan: String,
        ask: String,
    },
    /// Its plan `plan` wasn't reviewed, as `why`.
    PlanUnreviewed {
        session: String,
        plan: String,
        why: String,
    },
    /// The boss reviewed `plan`, and Desk refused it as `why`.
    PlanRefused {
        session: String,
        plan: String,
        why: String,
    },
    /// Its request `ask` waits on the person, as `why`.
    Waits {
        session: String,
        ask: String,
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        of: Option<Of>,
    },
    /// Its request `ask` is still the boss's, slow as `why`; once its
    /// decision is `given_up`, its session goes on without it.
    Slow {
        session: String,
        ask: String,
        why: String,
        given_up: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        of: Option<Of>,
    },
    /// Its request is the person's again: Act fully isn't in force for it.
    YoursAgain {
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        of: Option<Of>,
    },
    /// `more` of the oldest of these made room for newer ones before they
    /// were said.
    Crowded { more: usize },
}

impl Left {
    /// The request it is about, when it says.
    pub(crate) fn of(&self) -> Option<&Of> {
        match self {
            Self::Waits { of, .. } | Self::Slow { of, .. } | Self::YoursAgain { of, .. } => {
                of.as_ref()
            }
            _ => None,
        }
    }

    /// It, the person told the same already: only its boss is told.
    pub(crate) fn told_already(mut self) -> Self {
        if let Self::Waits { of: Some(o), .. }
        | Self::Slow { of: Some(o), .. }
        | Self::YoursAgain { of: Some(o), .. } = &mut self
        {
            o.told = true;
        }
        self
    }

    /// It and `older`, an earlier notice of the same request not handed yet,
    /// as one: the newer, but why the request was left is never lost to
    /// [`GONE`], whichever came first. The person hears it unless they were
    /// told both already.
    pub(crate) fn over(self, older: Self) -> Self {
        let told = [&older, &self]
            .iter()
            .all(|l| l.of().is_some_and(|of| of.told));
        let terminal = [&older, &self]
            .iter()
            .any(|l| l.of().is_some_and(|of| of.terminal));
        let failed = self
            .of()
            .and_then(|of| of.failed.clone())
            .or_else(|| older.of().and_then(|of| of.failed.clone()));
        let gone = |l: &Self| matches!(l, Self::Waits { why, .. } if why == GONE);
        // With one of them [`GONE`], why it was left is the other's; a try
        // to come, or a decision to make, is over once its terminal asks.
        let keeps_older = match gone(&self) {
            true => matches!(older, Self::Waits { .. }),
            false => gone(&older) && !matches!(self, Self::Waits { .. }),
        };
        let mut one = if keeps_older { older } else { self };
        if let Self::Waits { of: Some(o), .. }
        | Self::Slow { of: Some(o), .. }
        | Self::YoursAgain { of: Some(o), .. } = &mut one
        {
            (o.told, o.terminal, o.failed) = (told, terminal, failed);
        }
        one
    }

    /// What the person reads: where they answer it too, when only its
    /// session's terminal can and why it was left doesn't say so.
    pub(crate) fn words(&self) -> String {
        let said = self.said();
        let says_where = match self {
            Self::Waits { why, .. } => {
                why == GONE || why == ASKS_THERE || why.ends_with(NEEDS_THERE)
            }
            _ => false,
        };
        if says_where || !self.of().is_some_and(|of| of.terminal) {
            return said;
        }
        let end = if said.ends_with(['.', '?', '!']) {
            ""
        } else {
            "."
        };
        format!("{said}{end} Only its session's terminal can answer it now.")
    }

    fn said(&self) -> String {
        match self {
            Self::Asks { session, ask } => format!("{session} asks: {ask}"),
            Self::Unanswered {
                session,
                ask,
                why,
                terminal,
            } => {
                let place = if *terminal { ", in its terminal" } else { "" };
                format!("{session} asks “{ask}”. I couldn't answer it, as {why}: it's yours{place}.")
            }
            Self::AnswerRefused { session, ask, why } => {
                format!("{session} asks “{ask}”. I answered, but Desk refused it: {why}")
            }
            Self::PlanAsks { session, plan, ask } => {
                format!("{session}'s plan “{plan}” waits for you: {ask}")
            }
            Self::PlanUnreviewed { session, plan, why } => format!(
                "{session}'s plan “{plan}” waits for you in its terminal: I couldn't review it, as {why}."
            ),
            Self::PlanRefused { session, plan, why } => format!(
                "{session}'s plan “{plan}” waits for you: I reviewed it, but Desk refused it: {why}"
            ),
            Self::Waits {
                session, ask, why, ..
            } => {
                format!("{session} is waiting on you to allow {ask}: {why}")
            }
            Self::Slow {
                session,
                ask,
                why,
                given_up,
                ..
            } => match given_up {
                true => format!(
                    "{session} asks for {ask}, and I couldn't decide it, as {why}. I told it to go on with everything else and ask again later."
                ),
                false => format!("{session} asks for {ask}: {why}"),
            },
            Self::YoursAgain { session, .. } => format!(
                "{session}'s request is yours again: Act fully isn't in force for it now, so I didn't do what I decided"
            ),
            Self::Crowded { more } => format!(
                "{more} more things I left to you came faster than I could tell you here: see those sessions in Desk there"
            ),
        }
    }

    /// It with each of its words made by `f`.
    pub(crate) fn with_text(self, f: impl Fn(String) -> String) -> Self {
        match self {
            Self::Asks { session, ask } => Self::Asks {
                session: f(session),
                ask: f(ask),
            },
            Self::Unanswered {
                session,
                ask,
                why,
                terminal,
            } => Self::Unanswered {
                session: f(session),
                ask: f(ask),
                why: f(why),
                terminal,
            },
            Self::AnswerRefused { session, ask, why } => Self::AnswerRefused {
                session: f(session),
                ask: f(ask),
                why: f(why),
            },
            Self::PlanAsks { session, plan, ask } => Self::PlanAsks {
                session: f(session),
                plan: f(plan),
                ask: f(ask),
            },
            Self::PlanUnreviewed { session, plan, why } => Self::PlanUnreviewed {
                session: f(session),
                plan: f(plan),
                why: f(why),
            },
            Self::PlanRefused { session, plan, why } => Self::PlanRefused {
                session: f(session),
                plan: f(plan),
                why: f(why),
            },
            Self::Waits {
                session,
                ask,
                why,
                of,
            } => Self::Waits {
                session: f(session),
                ask: f(ask),
                why: f(why),
                of: of.map(|o| o.with_text(f)),
            },
            Self::Slow {
                session,
                ask,
                why,
                given_up,
                of,
            } => Self::Slow {
                session: f(session),
                ask: f(ask),
                why: f(why),
                given_up,
                of: of.map(|o| o.with_text(f)),
            },
            Self::YoursAgain { session, of } => Self::YoursAgain {
                session: f(session),
                of: of.map(|o| o.with_text(f)),
            },
            Self::Crowded { more } => Self::Crowded { more },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Left, Of, ASKS_THERE, GONE};

    /// Two notices of one request as one: the person reads why it was left
    /// and that only its terminal answers it, whichever came first, each
    /// said once.
    #[test]
    fn joined_notices_say_why_and_where_it_is_answered() {
        let waits = |why: &str, terminal: bool| Left::Waits {
            session: "VEL-9".into(),
            ask: "`gh pr merge 7`".into(),
            why: why.into(),
            of: Some(Of {
                session: uuid::Uuid::nil(),
                approval: uuid::Uuid::nil(),
                failed: None,
                told: false,
                terminal,
            }),
        };
        let (real, gone) = (waits("may it merge #7?", false), waits(GONE, true));
        let both = "VEL-9 is waiting on you to allow `gh pr merge 7`: may it merge #7? Only its \
                    session's terminal can answer it now.";
        assert_eq!(gone.clone().over(real.clone()).words(), both);
        assert_eq!(real.clone().over(gone.clone()).words(), both);
        assert!(!real.words().contains("terminal"), "Desk still answers it");
        for why in [GONE, ASKS_THERE] {
            let words = waits(why, true).words();
            assert_eq!(words.matches("terminal").count(), 1, "{words}");
        }
    }

    #[test]
    fn what_is_left_reads_the_same_wherever_it_is_said() {
        let left = Left::Unanswered {
            session: "VEL-9".into(),
            ask: "Ship it?".into(),
            why: "its model failed: down".into(),
            terminal: true,
        };
        assert_eq!(
            left.words(),
            "VEL-9 asks “Ship it?”. I couldn't answer it, as its model failed: down: it's yours, in its terminal."
        );
        let wire = serde_json::to_value(&left).unwrap();
        assert_eq!(wire["kind"], "unanswered");
        assert_eq!(serde_json::from_value::<Left>(wire).unwrap(), left);
        assert_eq!(
            left.with_text(|t| t.to_uppercase()).words(),
            "VEL-9 asks “SHIP IT?”. I couldn't answer it, as ITS MODEL FAILED: DOWN: it's yours, in its terminal."
        );
        assert!(
            serde_json::from_value::<Left>(serde_json::json!({"kind": "said", "text": "hi"}))
                .is_err()
        );
    }

    #[test]
    fn a_machine_that_doesnt_say_which_request_is_read_and_one_that_does_too() {
        let old = serde_json::json!({"kind": "waits", "session": "VEL-9", "ask": "`ls`",
                                     "why": "x"});
        let left: Left = serde_json::from_value(old.clone()).unwrap();
        assert!(left.of().is_none());
        assert_eq!(serde_json::to_value(&left).unwrap(), old);
        let id = uuid::Uuid::new_v4();
        let mut new = old;
        new["of"] = serde_json::json!({"session": id, "approval": id, "failed": "down"});
        let left: Left = serde_json::from_value(new).unwrap();
        let hidden = left.told_already().with_text(|t| t.to_uppercase());
        let of = hidden.of().unwrap();
        assert!(of.told && of.approval == id);
        assert_eq!(of.failed.as_deref(), Some("DOWN"));
    }
}
