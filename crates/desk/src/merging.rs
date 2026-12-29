//! What a session under a boss at Act fully is told of merging its own
//! pull request (VEL-88, 26 Dec: a fixed note told sessions on hold to
//! merge, "no review needs to approve it first", over the person's own rule
//! that a merge waits for its review).
//!
//! One answer ([`Desk::merging`](crate::Desk::merging)) for every
//! automatic note that speaks of it: what the line says of the boss, CI gone
//! green, a review's verdict, and a hold whose directive was withdrawn. The
//! stricter always wins: a hold, then
//! the person merging themselves, then any rule of theirs that speaks of
//! merging or reviews. A rule is never quoted or weighed here: some were
//! kept by a turn that had read outside content, and what one asks for is
//! the boss's to say. A hold given only in words isn't guessed at either:
//! each note says that one stands.
//!
//! No note says a review isn't needed. A rule in words nobody foresaw ("PRs
//! need a second pair of eyes") isn't found by [`speaks_of_it`], so the note
//! with no rule found names what the rules may ask for too: finding one only
//! makes the wording stricter.

use uuid::Uuid;

use crate::directive;

/// Said with every automatic note on a pull request's checks or review but
/// one that says the session is held: none of them ends a hold.
pub const HOLD_STANDS: &str = "Any hold Desk or the person has given you still stands, whatever an automatic note says: don't merge while it does.";

/// Said to a session Desk keeps a hold on.
const HELD: &str = "You are on hold: don't merge your pull request, whatever an automatic note says, until Desk tells you the hold is over.";

/// Said when the person merges their pull requests themselves.
const PERSONS: &str = "Don't merge your pull request: the person merges it themselves.";

/// Said with the person's rules: who knows whether they are met.
const ASK_FIRST: &str = "If you don't know that it is, ask Desk first.";

/// Whether a session may merge its own pull request, and on what.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Merging {
    /// Once its checks pass, and any review the person's rules ask for is
    /// done: no rule found speaks of merging or reviews.
    Own,
    /// Once its checks pass and what the person's rules ask for is done:
    /// they have some that speak of merging or reviews, or they can't be
    /// read here (a boss served from another computer keeps them there).
    Rules,
    /// Never: the person merges.
    Persons,
    /// Not now: it is held.
    Held,
}

impl Merging {
    /// What the person's answer to the starter directive on merging leaves:
    /// `answer`, its key and the rule kept for it. One kept with other
    /// words than today's answer has (an older one asked for a review) is
    /// a rule like any other.
    pub fn answered(answer: Option<(&str, &str)>) -> Self {
        match answer {
            None => Self::Own,
            Some(("no", _)) => Self::Persons,
            Some((key, then)) => match directive::find("merge").and_then(|d| d.answer(key)) {
                Some(a) if a.then == then => Self::Own,
                _ => Self::Rules,
            },
        }
    }

    /// What its line says of it, after what its boss does.
    pub fn said(self) -> String {
        match self {
            Self::Own => format!("Merge your own pull request yourself once its checks pass and any review the person's rules ask for is done, pinned to that head with --match-head-commit, unless those rules leave the merge to the person. {HOLD_STANDS}"),
            Self::Rules => format!("Merge your own pull request yourself only once its checks pass and what the person's rules ask for before a merge, any review included, is done, pinned to that head with --match-head-commit. {ASK_FIRST} {HOLD_STANDS}"),
            Self::Persons => PERSONS.into(),
            Self::Held => HELD.into(),
        }
    }

    /// What it is told once CI is green on its pull request `n` at `head`.
    pub fn once_green(self, n: u64, head: &str) -> String {
        let pinned =
            format!("pinned to that head (gh pr merge {n} --squash --match-head-commit {head})");
        match self {
            Self::Own => format!("Once its work is done, and any review the person's rules ask for is done too, merge it yourself, {pinned}, unless those rules leave the merge to the person. {HOLD_STANDS}"),
            Self::Rules => format!("Once its work is done, and what the person's rules ask for before a merge, any review included, is done too, merge it yourself, {pinned}. {ASK_FIRST} {HOLD_STANDS}"),
            Self::Persons => PERSONS.into(),
            Self::Held => HELD.into(),
        }
    }

    /// What it is told to do with the changes a review asked for.
    pub fn once_changed(self) -> String {
        match self {
            Self::Own => format!("Make them and push; once every check passes at your new head, and any review of it the person's rules ask for is done, merge it yourself, unless those rules leave the merge to the person. {HOLD_STANDS}"),
            Self::Rules => format!("Make them and push; once every check passes at your new head, and what the person's rules ask for before a merge, any review of that head included, is done, merge it yourself. {ASK_FIRST} {HOLD_STANDS}"),
            Self::Persons => format!("Make them and push. {PERSONS}"),
            Self::Held => format!("Make them as far as your hold lets you. {HELD}"),
        }
    }

    /// What its boss is told becomes of the pull request, after "its
    /// session, ".
    pub fn told_boss(self) -> &'static str {
        match self {
            Self::Own => "which merges once its checks pass and any review the person's rules ask for is done",
            Self::Rules => "which merges once its checks pass and what the person's rules ask for before a merge is done",
            Self::Persons => "which leaves the merge to the person",
            Self::Held => "which is on hold and merges nothing until you end that",
        }
    }
}

/// How a session is told that its hold for `directive` is over: said once,
/// as its line keeps it. A directive withdrawn never stands again, so no
/// later hold is for the same one.
pub fn hold_said(directive: Uuid) -> String {
    let short = directive.simple().to_string();
    format!(
        "The hold Desk kept on you for the person's directive {} is over",
        &short[..8]
    )
}

/// What a session is told once `directive`, which its hold was for, no
/// longer stands, with what `merging` lets it do now; none when its boss
/// doesn't act fully, and merging isn't spoken of.
pub fn hold_over(directive: Uuid, merging: Option<Merging>) -> String {
    let next = merging.map_or_else(
        || format!("Carry on with your ticket as it stands. {HOLD_STANDS}"),
        Merging::said,
    );
    format!(
        "{}: that directive no longer stands. That ends this hold alone. {next}",
        hold_said(directive)
    )
}

/// Whether `rule`, one of the person's in words, speaks of merging or of
/// reviews: it may ask for more than green checks before a merge. Read
/// widely on purpose: one that asks for nothing more only has the session
/// told to mind it.
pub fn speaks_of_it(rule: &str) -> bool {
    rule.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| {
            ["merg", "review", "approv"]
                .iter()
                .any(|s| w.starts_with(s))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "1111111111111111111111111111111111111111";

    /// Each note that speaks of merging, as `m` words it.
    fn notes(m: Merging) -> [String; 3] {
        [m.said(), m.once_green(7, HEAD), m.once_changed()]
    }

    #[test]
    fn a_session_on_hold_is_told_so_and_never_to_merge() {
        for note in notes(Merging::Held) {
            assert!(note.contains("You are on hold: don't merge"), "{note}");
            assert!(!note.contains("merge it yourself"), "{note}");
            assert!(!note.contains("Merge your own"), "{note}");
            assert!(!note.contains("gh pr merge"), "{note}");
            assert!(!note.to_lowercase().contains("no review"), "{note}");
        }
    }

    #[test]
    fn with_a_rule_on_merging_no_note_says_a_review_isnt_needed() {
        for note in notes(Merging::Rules) {
            assert!(!note.to_lowercase().contains("no review"), "{note}");
            assert!(note.contains("the person's rules ask for"), "{note}");
            assert!(note.contains("any review"), "{note}");
            assert!(note.contains("ask Desk first"), "{note}");
            assert!(note.contains(HOLD_STANDS), "{note}");
        }
        for note in notes(Merging::Persons) {
            assert!(note.contains("the person merges it themselves"), "{note}");
            assert!(!note.to_lowercase().contains("no review"), "{note}");
            assert!(!note.contains("gh pr merge"), "{note}");
        }
    }

    #[test]
    fn with_no_hold_and_no_rule_it_may_merge_its_own_and_a_hold_in_words_stands() {
        for note in notes(Merging::Own) {
            assert!(note.to_lowercase().contains("merge"), "{note}");
            assert!(!note.to_lowercase().contains("no review"), "{note}");
            assert!(note.contains("any review"), "{note}");
            assert!(
                note.contains("the person's rules ask for is done"),
                "{note}"
            );
            assert!(
                note.contains("unless those rules leave the merge to the person"),
                "{note}"
            );
            assert!(note.contains(HOLD_STANDS), "{note}");
        }
        assert!(Merging::Own.once_green(7, HEAD).contains(&format!(
            "gh pr merge 7 --squash --match-head-commit {HEAD}"
        )));
    }

    /// A note is its boss's message to the session: none reads as waiting
    /// on an answer, which would wake the boss or ask the person.
    #[test]
    fn no_note_reads_as_waiting_on_an_answer() {
        for m in [
            Merging::Own,
            Merging::Rules,
            Merging::Persons,
            Merging::Held,
        ] {
            for note in notes(m) {
                assert!(!crate::line::holds(&note, "Desk"), "{note}");
                assert!(!crate::line::holds(&note, "Sarah"), "{note}");
                assert!(!crate::line::holds_for_person(&note), "{note}");
            }
        }
        for m in [
            None,
            Some(Merging::Own),
            Some(Merging::Rules),
            Some(Merging::Persons),
        ] {
            let note = hold_over(Uuid::new_v4(), m);
            assert!(!crate::line::holds(&note, "Desk"), "{note}");
            assert!(!crate::line::holds_for_person(&note), "{note}");
        }
    }

    #[test]
    fn an_answer_is_read_by_the_rule_kept_for_it() {
        let d = directive::find("merge").unwrap();
        let now = |key: &'static str| Some((key, d.answer(key).unwrap().then));
        assert_eq!(Merging::answered(None), Merging::Own);
        assert_eq!(Merging::answered(now("yes")), Merging::Own);
        assert_eq!(Merging::answered(now("checks")), Merging::Own);
        assert_eq!(Merging::answered(now("no")), Merging::Persons);
        // What "After checks pass" kept before: still the person's rule.
        assert_eq!(
            Merging::answered(Some((
                "checks",
                "merge only once CI is green and any review is done"
            ))),
            Merging::Rules
        );
    }

    #[test]
    fn a_rule_that_speaks_of_merging_or_reviews_is_told_from_the_rest() {
        for rule in [
            "a session's pull request is ready to merge → merge only once CI is green and any review is done",
            "Merging PRs: only after an independent review",
            "Nothing ships unless I approved it",
            "Have every PR reviewed",
        ] {
            assert!(speaks_of_it(rule), "{rule}");
        }
        for rule in [
            "Keep each session's work on its own branch",
            "Releases need my OK",
            "Send me previews of the emerging designs",
            // Missed, and no harm: no note says a review isn't needed.
            "PRs need a second pair of eyes",
        ] {
            assert!(!speaks_of_it(rule), "{rule}");
        }
    }
}
