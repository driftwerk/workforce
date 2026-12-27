//! What a round of a boss conversation is given: its pending notices,
//! oldest first, as many as one round holds, rendered as one input.

use std::collections::HashSet;

use chrono_tz::Tz;
use uuid::Uuid;
use workforce_common::session::WordsAt;

use super::store::{Notice, NoticeKind};
use super::work::asks::ask_handle;
use crate::desk_surface::CHECK_IN;

/// The most notices one round is given, and the most of their text: the
/// rest wait for the next round. A session's turn is its card, so the
/// bound on their text is a safety net.
pub const ROUND_NOTICES: usize = 40;
pub const ROUND_CHARS: usize = 48_000;

const HEAD: &str = "[Notices since your last look, oldest first]";
/// What a round carrying the person's own words alone tells the boss
/// first.
pub const REPLYING: &str = "[The person wrote to you] The words you end this turn with reach them \
as your reply to what they wrote: give your whole answer there, with every diagram, table, code \
block or image in it. Words between your calls reach no one.";
/// What a round carrying the person's own words among other notices tells
/// the boss first: its closing words may be about those, so they reach no
/// one.
pub const TELLING: &str = "[The person wrote to you, among other notices] Answer them with \
crew.tell_person, your whole answer with every diagram, table, code block or image in it, and \
done: true when it finishes what they asked. When their request goes on past this turn (a session \
works on it, it waits on something), hold it with crew.work as waiting on that, and a short tell \
of where it stands answers them for now. This turn carries other notices too, so the words you \
end it with reach no one, nor do words between your calls.";
/// What the key of the notice briefing a helper on its ask starts with.
pub const BRIEF: &str = "helper:brief:";
/// What a round's parts, and its entries, are set apart by.
const APART: &str = "\n\n";
pub(crate) const AGAIN: &str = "(again: you may have seen this before the last turn ended)";
/// What the notices a runner gives a running turn are known by there.
const GIVEN: &str = "boss:";

/// What notices given to a running turn under `give` are known by in it.
pub fn given_as(give: &str) -> String {
    format!("{GIVEN}{give}")
}

/// Whether `external_id` is of notices a boss's runner gave a running turn:
/// ones its run never read are the runner's to give again.
pub fn is_given(external_id: &str) -> bool {
    external_id.starts_with(GIVEN)
}

/// How many of `pending`, oldest first, one round is given: up to
/// [`ROUND_NOTICES`] and [`ROUND_CHARS`], and never none of a nonempty
/// inbox, however long its first notice.
pub fn next_batch(pending: &[Notice]) -> usize {
    let taken = pending
        .iter()
        .take(ROUND_NOTICES)
        .scan(0usize, |chars, n| {
            *chars += n.notice.text.chars().count();
            Some(*chars)
        })
        .take_while(|&chars| chars <= ROUND_CHARS)
        .count();
    taken.max(usize::from(!pending.is_empty()))
}

/// The phones any of `notices` came from.
pub fn phones(notices: &[Notice]) -> HashSet<Uuid> {
    notices.iter().filter_map(|n| n.phone).collect()
}

/// What of `notices` goes in a turn on words from `phones`, `limited` being
/// those that may not run things now. One holds its turn to what it may do,
/// so its words get a turn of their own: nothing else is held for them, and
/// nothing they ask is done for another.
pub fn alike(notices: &[Notice], phones: &HashSet<Uuid>, limited: &HashSet<Uuid>) -> Vec<Notice> {
    let held = phones.iter().find(|p| limited.contains(p));
    notices
        .iter()
        .filter(|n| n.phone.as_ref().filter(|p| limited.contains(p)) == held)
        .cloned()
        .collect()
}

/// Whether `n` is a notice beside the person's words: neither theirs nor a
/// helper's brief on their ask.
pub fn beside(n: &Notice) -> bool {
    n.notice.kind != NoticeKind::Person && !briefs(n)
}

/// Whether `n` briefs a helper on the person's ask it helps with.
pub fn briefs(n: &Notice) -> bool {
    n.notice.kind == NoticeKind::Handed && n.notice.dedupe.starts_with(BRIEF)
}

/// What a running turn was given before a follow-up: the person's words,
/// and other notices beside them ([`beside`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Before {
    pub words: bool,
    pub beside: bool,
}

/// A round's input: Desk's mark that it isn't the person's own message,
/// what is owed whole first (`regiven`), that its closing words are its
/// reply when `batch` carries the person's words alone ([`REPLYING`]) or
/// that a tell is when it carries other notices too ([`TELLING`]), then
/// `batch` numbered in order; and where each of the person's words in it
/// sits.
pub fn laid_out(regiven: Option<&str>, batch: &[Notice], tz: Tz) -> (String, Vec<WordsAt>) {
    followed_up(regiven, batch, tz, Before::default())
}

/// [`laid_out`] for `batch` followed up into a turn given what `before`
/// says: one whose words reached the person or no one by the turn as a
/// whole, so a turn that heard them is told a tell is their answer once
/// other notices come too, before them or after.
pub fn followed_up(
    regiven: Option<&str>,
    batch: &[Notice],
    tz: Tz,
    before: Before,
) -> (String, Vec<WordsAt>) {
    let entries: Vec<(String, Option<usize>)> = batch
        .iter()
        .enumerate()
        .map(|(i, n)| entry(i + 1, n, tz))
        .collect();
    let words = entries
        .iter()
        .zip(batch)
        .rev()
        .scan(0, |after, ((line, tail), n)| {
            let at = tail
                .map(|tail| WordsAt::new(n.notice.dedupe.clone(), &n.notice.text, *after + tail));
            *after += line.len() + APART.len();
            Some(at)
        })
        .flatten()
        .collect();
    let notices = (!batch.is_empty()).then(|| {
        let lines: Vec<String> = entries.into_iter().map(|(line, _)| line).collect();
        format!("{HEAD}\n\n{}", lines.join(APART))
    });
    let theirs = batch
        .iter()
        .any(|n| n.notice.kind == NoticeKind::Person || briefs(n));
    let others = batch.iter().any(beside);
    let replying = (theirs || (before.words && others)).then(|| match others || before.beside {
        true => TELLING.to_string(),
        false => REPLYING.to_string(),
    });
    let text = std::iter::once(CHECK_IN.to_string())
        .chain(regiven.map(str::to_string))
        .chain(replying)
        .chain(notices)
        .collect::<Vec<_>>()
        .join(APART);
    (text, words)
}

/// Notice `n` as entry `number`: the person's own words said as theirs,
/// with the handle of their ask, and how many bytes of the entry follow
/// those words.
fn entry(number: usize, n: &Notice, tz: Tz) -> (String, Option<usize>) {
    let at = n.notice.at.with_timezone(&tz).format("%H:%M");
    let again = match n.gives > 0 {
        true => format!(" {AGAIN}"),
        false => String::new(),
    };
    match n.notice.kind {
        NoticeKind::Person => {
            let handle = ask_handle(n)
                .map(|h| format!("\n(On your work list as ask {h}.)"))
                .unwrap_or_default();
            (
                format!(
                    "{number}. {at} · the person wrote to you{again}:\n{}{handle}",
                    n.notice.text
                ),
                Some(handle.len()),
            )
        }
        kind => (
            format!(
                "{number}. {at} · {}{again}\n{}",
                kind.as_str(),
                n.notice.text
            ),
            None,
        ),
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use uuid::Uuid;

    use super::*;
    use crate::boss::store::{NewNotice, NoticeState};

    fn notice(seq: i64, kind: NoticeKind, text: &str, gives: i32) -> Notice {
        Notice {
            seq,
            notice: NewNotice {
                conversation: Uuid::nil(),
                kind,
                source: "desk".into(),
                about: None,
                dedupe: seq.to_string(),
                text: text.into(),
                at: Utc.with_ymd_and_hms(2026, 12, 11, 14, 2, 0).unwrap(),
                digest: None,
            },
            recorded_at: Utc::now(),
            state: NoticeState::Pending,
            given_turn: None,
            given_at: None,
            gives,
            done_at: None,
            note: None,
            waited_at: None,
            wait_claimed_at: None,
            ended_well: None,
            phone: None,
        }
    }

    #[test]
    fn a_round_takes_the_oldest_up_to_its_count_or_its_length_and_never_none() {
        let many: Vec<Notice> = (0..50)
            .map(|i| notice(i, NoticeKind::TurnEnd, "done", 0))
            .collect();
        assert_eq!(next_batch(&many), ROUND_NOTICES);

        let long = "x".repeat(20_000);
        let heavy: Vec<Notice> = (0..5)
            .map(|i| notice(i, NoticeKind::TurnEnd, &long, 0))
            .collect();
        assert_eq!(next_batch(&heavy), 2, "48k characters hold two of 20k");

        let huge = [notice(0, NoticeKind::TurnEnd, &"x".repeat(200_000), 0)];
        assert_eq!(next_batch(&huge), 1, "one too long for a round still goes");
        assert_eq!(next_batch(&[]), 0);
    }

    #[test]
    fn a_round_is_marked_not_the_person_s_numbers_its_notices_and_says_which_may_be_seen() {
        let batch = [
            notice(1, NoticeKind::TurnEnd, "Ticket 3 finished.", 0),
            notice(2, NoticeKind::WatchEnd, "PR #618 is green.", 1),
            notice(3, NoticeKind::Person, "Leave the export alone.", 0),
        ];
        let (said, _) = laid_out(
            Some("[Your work list's open items]"),
            &batch,
            chrono_tz::UTC,
        );
        assert!(said.starts_with(CHECK_IN), "{said}");
        let (list, notices) = (
            said.find("[Your work list's open items]").unwrap(),
            said.find(HEAD).unwrap(),
        );
        assert!(list < notices, "the list comes before the notices");
        assert!(
            said.contains("1. 14:02 · turn_end\nTicket 3 finished."),
            "{said}"
        );
        assert!(
            said.contains(&format!("2. 14:02 · watch_end {AGAIN}")),
            "{said}"
        );
        assert!(
            said.contains(&format!(
                "3. 14:02 · the person wrote to you:\nLeave the export alone.\n(On your work list as ask {}.)",
                &crate::boss::work::asks::ask_id(Uuid::nil(), "3").to_string()[..8]
            )),
            "{said}"
        );
        assert!(
            !said.contains("1. 14:02 · turn_end\nTicket 3 finished.\n(On"),
            "only the person's words are asks: {said}"
        );
        assert_eq!(laid_out(None, &[], chrono_tz::UTC).0, CHECK_IN);
    }

    #[test]
    fn a_round_says_where_each_of_the_person_s_words_sit_in_it_by_their_key() {
        let batch = [
            notice(1, NoticeKind::Person, "Ship the export.", 0),
            notice(2, NoticeKind::TurnEnd, "Ship the export.", 0),
            notice(3, NoticeKind::Person, "«and the PRs»", 1),
        ];
        let (said, words) = laid_out(Some("[Your work list]"), &batch, chrono_tz::UTC);
        let placed: Vec<(&str, &str)> = words
            .iter()
            .map(|w| (w.key.as_str(), &said[w.within(&said).unwrap()]))
            .collect();
        assert_eq!(
            placed,
            [("3", "«and the PRs»"), ("1", "Ship the export.")],
            "the person's alone: {said}"
        );
        assert!(laid_out(None, &[], chrono_tz::UTC).1.is_empty());
    }

    #[test]
    fn a_round_of_the_person_s_words_alone_says_its_closing_words_are_its_reply_and_no_other_does()
    {
        let theirs = [notice(1, NoticeKind::Person, "Draw the release flow.", 0)];
        let (said, words) = laid_out(Some("[Your work list]"), &theirs, chrono_tz::UTC);
        let (list, replying, notices) = (
            said.find("[Your work list]").unwrap(),
            said.find(REPLYING).unwrap(),
            said.find(HEAD).unwrap(),
        );
        assert!(list < replying && replying < notices, "{said}");
        assert_eq!(
            &said[words[0].within(&said).unwrap()],
            "Draw the release flow."
        );
        let others = [notice(1, NoticeKind::TurnEnd, "Ticket 3 finished.", 0)];
        assert!(!laid_out(None, &others, chrono_tz::UTC).0.contains(REPLYING));
        let mixed = [
            notice(1, NoticeKind::TurnEnd, "Ticket 3 finished.", 0),
            notice(2, NoticeKind::Person, "Draw the release flow.", 0),
        ];
        let (said, words) = laid_out(None, &mixed, chrono_tz::UTC);
        assert!(
            said.contains(TELLING)
                && !said.contains(REPLYING)
                && said.contains("Ticket 3 finished."),
            "a round mixing their words with notices answers them with a tell: {said}"
        );
        assert_eq!(
            &said[words[0].within(&said).unwrap()],
            "Draw the release flow."
        );
        let mut brief = notice(1, NoticeKind::Handed, "You are at work on ask ab12cd34.", 0);
        brief.notice.dedupe = format!("{BRIEF}1");
        assert!(
            laid_out(None, std::slice::from_ref(&brief), chrono_tz::UTC)
                .0
                .contains(REPLYING),
            "a helper briefed on their ask replies to them"
        );
        brief.notice.dedupe = "handed:7".into();
        assert!(!laid_out(None, &[brief], chrono_tz::UTC)
            .0
            .contains(REPLYING));
    }

    /// A follow-up is laid out for the turn as a whole: the person's words
    /// into a turn given other notices, or other notices into one that heard
    /// them, are answered with a tell.
    #[test]
    fn a_follow_up_says_a_tell_answers_the_person_once_the_turn_mixes_their_words_with_notices() {
        let theirs = [notice(2, NoticeKind::Person, "Draw the release flow.", 0)];
        let others = [notice(3, NoticeKind::TurnEnd, "Ticket 3 finished.", 0)];
        let laid = |batch: &[Notice], words: bool, beside: bool| {
            followed_up(None, batch, chrono_tz::UTC, Before { words, beside }).0
        };
        assert!(laid(&theirs, false, true).contains(TELLING));
        assert!(laid(&others, true, false).contains(TELLING));
        let alone = laid(&theirs, true, false);
        assert!(
            alone.contains(REPLYING) && !alone.contains(TELLING),
            "{alone}"
        );
        let unheard = laid(&others, false, true);
        assert!(
            !unheard.contains(REPLYING) && !unheard.contains(TELLING),
            "{unheard}"
        );
    }
}
