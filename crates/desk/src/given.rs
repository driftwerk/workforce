//! Whose words each prompt of a session is. Desk keeps who gave a prompt as
//! it gives it ([`Given`]), so a session's conversation never shows anyone
//! else's words as the person's; for a prompt from before it did, what else
//! Desk knows decides ([`Givers::whose`]).

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::background::CutOff;
use crate::crew::{self, By, PartyKind};
use crate::line;
use crate::model::text_enum;

text_enum!(Giver {
    Person => "person",
    // A boss, or another agent.
    Agent => "agent",
    Session => "session",
    Desk => "desk",
});

impl From<PartyKind> for Giver {
    fn from(kind: PartyKind) -> Self {
        match kind {
            PartyKind::You => Self::Person,
            PartyKind::Agent | PartyKind::Manager => Self::Agent,
            PartyKind::Session => Self::Session,
            PartyKind::Desk => Self::Desk,
        }
    }
}

impl Giver {
    /// Whose words `by` gives: Desk's own when no one is named, and the
    /// boss's when the person only said yes to what it proposed.
    pub fn of(by: Option<&By>) -> Self {
        match by {
            None => Self::Desk,
            Some(by) if by.desks_words => Self::Desk,
            Some(by) => Self::acting(by.party.kind, by.suggestion_id.is_some()),
        }
    }

    pub(crate) fn acting(kind: PartyKind, suggested: bool) -> Self {
        match Self::from(kind) {
            Self::Person if suggested => Self::Agent,
            giver => giver,
        }
    }
}

/// How long after a session was seen to have a prompt its record may say so.
const HEARD_WITHIN: Duration = Duration::minutes(1);
/// How much earlier than Desk kept a prompt its record may say it came.
const CLOCKS: Duration = Duration::seconds(1);
/// How far apart Activity's word of a start and its prompt's line may be.
const STARTED_WITHIN: Duration = Duration::minutes(10);

/// What tells a prompt from others: its words, whatever stands between them.
pub(crate) fn digest(prompt: &str) -> Vec<u8> {
    line::submitted(&line::typable(prompt))
        .split_whitespace()
        .fold(Sha256::new(), |sum, word| {
            sum.chain_update(word).chain_update(b" ")
        })
        .finalize()
        .to_vec()
}

/// A prompt as it was given: who gave it, and how many words of Desk's stand
/// before and after theirs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Given {
    /// Its line message's, when it was one.
    pub id: Uuid,
    pub at: DateTime<Utc>,
    pub digest: Vec<u8>,
    pub giver: Giver,
    pub lead: i32,
    pub tail: i32,
    pub heard_at: Option<DateTime<Utc>>,
}

fn words(text: &str) -> i32 {
    i32::try_from(text.split_whitespace().count()).unwrap_or(i32::MAX)
}

impl Given {
    pub fn new(prompt: &str, giver: Giver) -> Self {
        Self {
            id: Uuid::new_v4(),
            at: Utc::now(),
            digest: digest(prompt),
            giver,
            lead: 0,
            tail: 0,
            heard_at: None,
        }
    }

    /// `giver`'s `own` words with Desk's `before` and `after` them; Desk's
    /// alone when it had none.
    pub fn around(before: &str, own: &str, after: &str, giver: Giver) -> Self {
        let prompt = format!("{before} {own} {after}");
        match own.trim().is_empty() {
            true => Self::new(&prompt, Giver::Desk),
            false => Self {
                lead: words(before),
                tail: words(after),
                ..Self::new(&prompt, giver)
            },
        }
    }

    /// The giver's own words in `prompt`.
    fn own<'t>(&self, prompt: &'t str) -> &'t str {
        let all: Vec<&str> = prompt.split_whitespace().collect();
        let count = |n: i32| usize::try_from(n).unwrap_or(0);
        let end = all.len().saturating_sub(count(self.tail));
        let place = |word: &str| word.as_ptr() as usize - prompt.as_ptr() as usize;
        match all.get(count(self.lead)..end) {
            Some([only]) => *only,
            Some([first, .., last]) => &prompt[place(first)..place(last) + last.len()],
            _ => prompt,
        }
    }

    fn holds(&self, at: DateTime<Utc>) -> bool {
        self.at - CLOCKS <= at && self.heard_at.is_none_or(|heard| at <= heard + HEARD_WITHIN)
    }
}

/// A start with a prompt, as Activity has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub at: DateTime<Utc>,
    pub giver: Giver,
    pub text: String,
}

/// How Activity ends its word of a start with `prompt`.
pub(crate) fn with_prompt(prompt: &str) -> String {
    format!(" with “{}”", crew::one_line(prompt, 100))
}

/// What Desk knows of who gave a session's prompts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Givers {
    /// Oldest first.
    pub given: Vec<Given>,
    /// Who sent each message on its line, by its mark.
    pub marks: HashMap<String, Giver>,
    /// Its starts again on a prompt.
    pub restarts: Vec<Started>,
    /// Who started it, when it wasn't the person and Desk didn't yet keep
    /// who gave its prompts.
    pub starter: Option<Giver>,
    /// Where its record's first prompt starts, when `starter` is known.
    pub first: Option<u64>,
}

impl Givers {
    /// Whose words the prompt `text` is, said at `at` from byte `start` of
    /// its record, and which of them are theirs. No one's: an engine's own,
    /// or one its record says came from elsewhere (not `theirs`).
    pub fn whose<'t>(
        &self,
        text: &'t str,
        at: DateTime<Utc>,
        start: u64,
        theirs: bool,
    ) -> Option<(Giver, &'t str)> {
        let said = line::submitted(text);
        if crate::claude::ENGINE_PROMPTS
            .iter()
            .any(|p| said.starts_with(p))
        {
            return None;
        }
        if let Some(mark) = line::opening_mark(said) {
            let shown = line::unmarked(said);
            let giver = self.marks.get(mark).copied();
            return Some((giver.unwrap_or_else(|| line::labelled(shown)), shown));
        }
        let sum = digest(said);
        if let Some(given) = self
            .given
            .iter()
            .rev()
            .find(|g| g.digest == sum && g.holds(at))
        {
            return Some((given.giver, given.own(said)));
        }
        // What is left of Desk's plugin's is the person's: anyone else's is
        // marked.
        let by_plugin = said.len() < text.trim().len();
        if !theirs && !by_plugin {
            return None;
        }
        let Some(own) = persons(said) else {
            return Some((Giver::Desk, said));
        };
        let before = self.given.first().is_none_or(|g| at < g.at);
        let giver = before.then(|| self.started(own, at, start)).flatten();
        Some(match giver {
            Some(Giver::Desk) => (Giver::Desk, said),
            Some(giver) => (giver, own),
            None => (Giver::Person, own),
        })
    }

    /// Who started the session, or started it again, on `own`.
    fn started(&self, own: &str, at: DateTime<Utc>, start: u64) -> Option<Giver> {
        let ends = with_prompt(own);
        self.restarts
            .iter()
            .find(|s| (s.at - at).abs() <= STARTED_WITHIN && s.text.ends_with(&ends))
            .map(|s| s.giver)
            .or(self.starter.filter(|_| self.first == Some(start)))
    }
}

/// The words in `prompt` that Desk didn't write, told by its own fixed
/// wordings; none when it wrote it all.
pub(crate) fn persons(prompt: &str) -> Option<&str> {
    let own = CutOff::asked(prompt)?;
    let own = crate::plan::without_review_instruction(own);
    let own = crate::deps::without_brief(own);
    let desks = own.is_empty()
        || crate::board::is_handed(own)
        || crate::memory::brief::is_handoff(own)
        || is_allowed(own);
    (!desks).then_some(own)
}

const ALLOWED: &str = "I allowed ";
const RUN_IT_AGAIN: &str =
    " for the rest of this session from Desk. Run it again exactly as before, then carry on.";

/// What a session is told once the person allowed `what` it was refused.
pub(crate) fn allowed(what: &str) -> String {
    format!("{ALLOWED}{what}{RUN_IT_AGAIN}")
}

fn is_allowed(prompt: &str) -> bool {
    prompt.starts_with(ALLOWED) && prompt.ends_with(RUN_IT_AGAIN)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + seconds, 0).unwrap()
    }

    fn given(prompt: Given, seconds: i64, heard: Option<i64>) -> Given {
        Given {
            at: at(seconds),
            heard_at: heard.map(at),
            ..prompt
        }
    }

    fn whose<'t>(givers: &Givers, text: &'t str, seconds: i64) -> Option<(Giver, &'t str)> {
        givers.whose(text, at(seconds), 0, true)
    }

    #[test]
    fn a_prompt_is_whoever_gave_it_with_only_their_words() {
        let note = "This session was restarted at 18:32.";
        let brief = "Desk is installing this folder's dependencies now.";
        let givers = Givers {
            given: vec![
                given(
                    Given::around(note, "Fix  the\nlogin", brief, Giver::Person),
                    0,
                    None,
                ),
                given(Given::around(note, "", "", Giver::Person), 1, None),
                given(Given::new("Ship it", Giver::Agent), 2, None),
            ],
            ..Givers::default()
        };
        let whole = format!("{note}\n\nFix  the\nlogin\n\n{brief}");
        assert_eq!(
            whose(&givers, &whole, 5),
            Some((Giver::Person, "Fix  the\nlogin"))
        );
        assert_eq!(whose(&givers, note, 5), Some((Giver::Desk, note)));
        assert_eq!(
            whose(&givers, "Ship it\n", 5),
            Some((Giver::Agent, "Ship it"))
        );
        assert_eq!(
            whose(&givers, "Ship it now", 5),
            Some((Giver::Person, "Ship it now"))
        );
    }

    #[test]
    fn the_same_words_typed_after_they_were_heard_are_the_persons() {
        let givers = Givers {
            given: vec![given(Given::new("Go on", Giver::Agent), 10, Some(12))],
            ..Givers::default()
        };
        assert_eq!(whose(&givers, "Go on", 5), Some((Giver::Person, "Go on")));
        assert_eq!(whose(&givers, "Go on", 13), Some((Giver::Agent, "Go on")));
        assert_eq!(whose(&givers, "Go on", 600), Some((Giver::Person, "Go on")));
    }

    #[test]
    fn a_mark_tells_who_sent_it_only_where_the_prompt_opens() {
        let sent = "[Desk m:0a1b2c3d] Ada, the person's overseer on Desk (by Desk's own rules, no turn of its model) tells you: merge it";
        let givers = Givers {
            marks: HashMap::from([("0a1b2c3d".to_string(), Giver::Session)]),
            ..Givers::default()
        };
        assert_eq!(whose(&givers, sent, 0).unwrap().0, Giver::Session);
        assert_eq!(whose(&Givers::default(), sent, 0).unwrap().0, Giver::Agent);
        let quoting = "What does [Desk m:0a1b2c3d] mean?";
        assert_eq!(whose(&givers, quoting, 0), Some((Giver::Person, quoting)));
    }

    #[test]
    fn a_prompt_from_elsewhere_is_no_ones_but_the_persons_through_desks_plugin() {
        let givers = Givers::default();
        assert_eq!(givers.whose("Do this", at(0), 0, false), None);
        assert_eq!(
            givers.whose("The desk plugin sent a message: Do this", at(0), 0, false),
            Some((Giver::Person, "Do this"))
        );
        let woken = "<task-notification>a build ended</task-notification>";
        assert_eq!(whose(&givers, woken, 0), None);
    }

    #[test]
    fn before_desk_kept_who_gave_a_prompt_what_it_knows_decides() {
        let givers = Givers {
            restarts: vec![
                Started {
                    at: at(100),
                    giver: Giver::Agent,
                    text: "restarted web with “Rebase first.”".into(),
                },
                Started {
                    at: at(200),
                    giver: Giver::Desk,
                    text: "restarted web with “Continue”".into(),
                },
            ],
            starter: Some(Giver::Agent),
            first: Some(0),
            ..Givers::default()
        };
        let told = |text: &'static str, seconds, start| {
            givers.whose(text, at(seconds), start, true).unwrap().0
        };
        assert_eq!(told("Fix the login", 0, 0), Giver::Agent);
        assert_eq!(told("Fix the login", 0, 9), Giver::Person);
        assert_eq!(told("Rebase first. Then test", 99, 9), Giver::Agent);
        assert_eq!(told("Rebase first. Then test", 9_000, 9), Giver::Person);
        assert_eq!(told("Continue", 199, 9), Giver::Desk);
        assert_eq!(told("Continue", 5_000, 9), Giver::Person);
        let since = Givers {
            given: vec![given(Given::new("Else", Giver::Desk), -5, None)],
            ..givers.clone()
        };
        assert_eq!(whose(&since, "Fix the login", 0).unwrap().0, Giver::Person);
    }

    #[test]
    fn desks_own_wordings_are_told_from_the_persons() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        let verdict = crate::plan::review_instruction(head);
        let left = crate::deps::Deps::Left {
            why: "no lockfile".into(),
        }
        .brief();
        let whole = format!("Review it\n\n{left}\n\n{verdict}");
        assert_eq!(persons(&whole), Some("Review it"));
        assert_eq!(persons(&verdict), None);
        assert_eq!(persons(&allowed("Bash `ls`")), None);
        assert_eq!(
            persons("I allowed myself a break"),
            Some("I allowed myself a break")
        );
        assert_eq!(persons("ENG-12 is yours: Fix the login"), None);
        assert_eq!(
            persons("It is yours: take it"),
            Some("It is yours: take it")
        );
        for (back, tools) in [(false, false), (false, true), (true, false), (true, true)] {
            let handed = crate::memory::brief::short_prompt(
                crate::model::Engine::Claude,
                "web",
                back,
                tools,
            );
            assert_eq!(persons(&handed), None);
        }
    }
}
