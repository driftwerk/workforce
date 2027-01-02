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
//!
//! Whether a merge is *let through* is read apart from that wording, and
//! never by a rule's word stems ([`Asks`], [`only_checks`]): a hold refuses
//! it, and any rule that isn't known to ask for passed checks alone has the
//! boss decide it (VEL-94).

use uuid::Uuid;

use crate::directive;
use crate::preference::Preference;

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

/// Why a merge whose checks passed isn't allowed at once, and is its boss's
/// to decide ([`Desk::merge_asks`](crate::Desk::merge_asks)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asks {
    /// The person has standing directives, or an order still open.
    Directed,
    /// A saved preference of theirs covers the session and may ask for more
    /// than passed checks, or their preferences couldn't be read.
    Preferred,
    /// The boss is served from another computer, which keeps their rules.
    Elsewhere,
}

impl Asks {
    /// What its session is told of it; `none` says why no check applies,
    /// when none does.
    pub fn said(self, none: Option<&str>) -> String {
        let why = match (self, none) {
            (Self::Directed, None) => return crate::plan::MERGE_DIRECTED.into(),
            (Self::Directed, Some(why)) => return crate::plan::merge_directed_unchecked(why),
            (Self::Preferred, _) => "a saved preference of the person's may ask for more, so Desk's boss decides this merge by it.",
            (Self::Elsewhere, _) => "the person's rules are kept on the computer Desk's boss runs on, so it decides this merge by them.",
        };
        match none {
            None => format!("Its checks passed; {why}"),
            Some(none) => format!("Desk read its checks: {none}; {why}"),
        }
    }
}

/// What a request does of merging a pull request, as Desk reads it
/// ([`Desk::merge_seen`](crate::Desk::merge_seen)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// It merges none.
    No,
    /// It seems to, or Desk can't tell that it doesn't: a commit's message
    /// that mentions one, a command in a variable.
    Unclear,
    /// It merges one.
    Merges,
}

/// Why a request by a session held for `directive` that Desk can't tell
/// merges nothing is refused.
pub fn held_unclear_why(directive: Uuid) -> String {
    let short = directive.simple().to_string();
    format!(
        "This session is on hold for the person's directive {}, and Desk can't tell that this merges nothing.",
        &short[..8]
    )
}

/// Why a merge by a session held for `directive` is refused.
pub fn held_why(directive: Uuid) -> String {
    let short = directive.simple().to_string();
    format!(
        "This session is on hold for the person's directive {}, so it merges nothing.",
        &short[..8]
    )
}

/// What a held session does instead of its merge.
pub const HELD_INSTEAD: &str = "Carry on with what your hold lets you do, and don't merge another way, until Desk tells you the hold is over. If this only mentions a merge and runs none, put that text in a file and run it again.";

/// Why a merge is refused while Desk can't read whether its session is held.
pub const HOLD_UNREAD: &str =
    "Desk couldn't read whether this session is on hold, so its merge isn't allowed for now.";

/// What a session does instead of one refused as [`HOLD_UNREAD`].
pub const HOLD_UNREAD_INSTEAD: &str =
    "Carry on with other work and ask again in a few minutes; don't merge another way.";

/// Whether `p` is known to ask nothing of a merge but that its checks
/// passed: the starter directive's own words for that, or words that say
/// only that, each of them known here ("a session wants to merge with CI
/// red → make it wait for green"). A word that isn't known, in its case or
/// in what to do, makes this false: unsure, a rule may ask for more.
pub fn only_checks(p: &Preference) -> bool {
    let starter = directive::find("merge").is_some_and(|d| {
        p.when_text == d.when
            && ["yes", "checks"]
                .iter()
                .any(|k| d.answer(k).is_some_and(|a| a.then == p.then_text))
    });
    starter || (merge_case(&p.when_text) && waits_for_green(&p.then_text))
}

/// `text` in lowercase words, its punctuation aside; none when it holds a
/// character no plain words of these do (a quote, a number sign, another
/// script's letter), which may say anything.
fn plain_words(text: &str) -> Option<Vec<String>> {
    let text = text.to_lowercase().replace('\u{2019}', "'");
    text.chars()
        .all(|c| c.is_ascii_lowercase() || " ',.-".contains(c))
        .then(|| {
            text.split([' ', ',', '.', '-'])
                .filter(|w| !w.is_empty())
                .map(str::to_string)
                .collect()
        })
}

/// Whether the case `when` is plainly a session's own merge, whatever its
/// checks say.
fn merge_case(when: &str) -> bool {
    const KNOWN: &[&str] = &[
        "a",
        "an",
        "the",
        "any",
        "its",
        "own",
        "session",
        "sessions",
        "session's",
        "wants",
        "to",
        "merge",
        "merges",
        "pull",
        "request",
        "requests",
        "pr",
        "prs",
        "is",
        "are",
        "ready",
        "for",
        "with",
        "ci",
        "check",
        "checks",
        "red",
        "green",
        "failing",
        "running",
        "pending",
    ];
    plain_words(when).is_some_and(|w| {
        w.iter().all(|w| KNOWN.contains(&w.as_str()))
            && w.iter().any(|w| w == "merge" || w == "merges")
    })
}

/// Whether `then` says only to merge once checks passed, or to wait until
/// they have.
fn waits_for_green(then: &str) -> bool {
    const MERGES: &[&str] = &["merge it", "merge", "it merges", "let it merge"];
    const WAITS: &[&str] = &["make it wait", "have it wait", "it waits", "wait"];
    const CHECKS: &[&str] = &[
        "ci", "the", "all", "every", "each", "its", "check", "checks", "is", "are", "has", "have",
    ];
    const PASSED: &[&str] = &["green", "pass", "passes", "passed"];
    let Some(words) = plain_words(then) else {
        return false;
    };
    let said = words.join(" ");
    let after = |leads: &[&str], links: &[&str]| {
        leads.iter().find_map(|l| {
            let rest = said.strip_prefix(l)?.strip_prefix(' ')?;
            let rest = rest.strip_prefix("only ").unwrap_or(rest);
            links
                .iter()
                .find_map(|k| rest.strip_prefix(k)?.strip_prefix(' '))
        })
    };
    let Some(rest) =
        after(MERGES, &["once", "when", "after", "if"]).or_else(|| after(WAITS, &["for", "until"]))
    else {
        return false;
    };
    // The checks, then that they passed, and nothing after it.
    let rest: Vec<&str> = rest.split(' ').collect();
    rest.split_last().is_some_and(|(last, checks)| {
        PASSED.contains(last) && checks.iter().all(|w| CHECKS.contains(w))
    })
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

    /// VEL-94: a preference is passed over for a merge only when every word
    /// of it is known to ask for passed checks alone; any other may ask for
    /// more, in words nobody foresaw too.
    #[test]
    fn only_a_rule_known_to_ask_for_passed_checks_alone_asks_for_nothing_more() {
        use crate::preference::{PrefScope, PrefSource, MAIN};
        let only = |when: &str, then: &str| {
            only_checks(&Preference::new(
                MAIN,
                when,
                then,
                PrefScope::All,
                PrefSource::Said,
            ))
        };
        let d = directive::find("merge").unwrap();
        for key in ["yes", "checks"] {
            assert!(only(d.when, d.answer(key).unwrap().then), "{key}");
        }
        assert!(!only(d.when, d.answer("no").unwrap().then));
        let wants = "When a session wants to merge";
        for (when, then) in [
            (
                "a session wants to merge with CI red",
                "make it wait for green",
            ),
            (wants, "merge it only once every check has passed."),
            (wants, "wait until CI is green"),
            (
                "a session's PR is ready to merge",
                "merge when all checks pass",
            ),
        ] {
            assert!(only(when, then), "{when} → {then}");
        }
        for (when, then) in [
            (wants, "merge only once CI is green and any review is done"),
            (wants, "merge it once CI is green, then tell me"),
            (wants, "get a second pair of eyes"),
            (wants, "don't merge"),
            (wants, "wait"),
            (wants, "wait for me"),
            // Green, and still not to merge.
            (wants, "make it wait if CI is green"),
            (wants, "merge it once CI is green twice"),
            (wants, "merge it once it's green on staging"),
            (wants, "merge it once CI is green ✋"),
            ("a session wants to merge a release", "wait for green"),
            ("a session wants to merge on Fridays", "wait for green"),
            // Of something else: it isn't known to ask nothing here.
            ("CI is red", "make it wait for green"),
            ("a session runs staging tests", "use the staging key"),
        ] {
            assert!(!only(when, then), "{when} → {then}");
        }
    }

    #[test]
    fn a_merge_left_to_its_boss_is_told_why() {
        assert_eq!(Asks::Directed.said(None), crate::plan::MERGE_DIRECTED);
        for asks in [Asks::Directed, Asks::Preferred, Asks::Elsewhere] {
            assert!(asks.said(None).starts_with("Its checks passed; "));
            let none = asks.said(Some("no check applies to it"));
            assert!(none.to_lowercase().contains("no check applies"), "{none}");
            assert!(!none.contains("checks passed"), "{none}");
        }
        assert!(!Asks::Preferred.said(None).contains("directive"));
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
