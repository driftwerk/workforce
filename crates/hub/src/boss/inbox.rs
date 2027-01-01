//! What a round of a boss conversation is given: its pending notices,
//! oldest first, as many as one round holds, rendered as one input.

use std::collections::HashSet;

use chrono_tz::Tz;
use uuid::Uuid;
use workforce_common::session::WordsAt;

use super::channels::{event_of, Event};
use super::person::SPOKEN;
use super::store::{NewNotice, Notice, NoticeKind};
use super::work::asks::ask_handle;
use crate::desk_surface::CHECK_IN;

/// Which conversation of a main family a notice recorded for main is for
/// (DW-1302 §3.2): main, the person's front, hears only what is theirs;
/// Watch, Desk's own lane beside it, the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lane {
    Front,
    Watch,
}

/// The lane of a notice of `kind`, a channel's telling of `event`.
pub(crate) fn lane(kind: NoticeKind, event: Option<Event>) -> Lane {
    match kind {
        NoticeKind::Person
        | NoticeKind::PersonElsewhere
        | NoticeKind::Preference
        | NoticeKind::Limit
        | NoticeKind::Draft
        | NoticeKind::CarryOn => Lane::Front,
        NoticeKind::Channel => match event {
            Some(Event::Wrote) => Lane::Front,
            Some(
                Event::Opened
                | Event::Needs
                | Event::Told
                | Event::Closed
                | Event::Failing
                | Event::Says
                | Event::Off
                | Event::Blocked
                | Event::Followed
                | Event::Answered
                | Event::Notes
                | Event::Unheard,
            )
            | None => Lane::Watch,
        },
        NoticeKind::TurnEnd
        | NoticeKind::Asked
        | NoticeKind::Request
        | NoticeKind::Failed
        | NoticeKind::Delivery
        | NoticeKind::WatchEnd
        | NoticeKind::Handed
        | NoticeKind::Due
        | NoticeKind::Quiet
        | NoticeKind::Roundup
        | NoticeKind::Plan
        | NoticeKind::Talk => Lane::Watch,
    }
}

/// The event `notice` tells of, when it is a channel's.
fn event_in(notice: &NewNotice) -> Option<Event> {
    match notice.kind {
        NoticeKind::Channel => event_of(&notice.dedupe),
        _ => None,
    }
}

/// The lane of `notice`.
pub(crate) fn lane_of(notice: &NewNotice) -> Lane {
    lane(notice.kind, event_in(notice))
}

/// Which of its pending notices a round of a conversation with lanes takes
/// first (DW-1302 §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heard {
    /// The person's own words: to it, or to a child that can't answer them.
    Words,
    /// Main's whole lane.
    Front,
}

impl Heard {
    /// Whether a notice of `kind`, a channel's telling of `event`, is one.
    pub(crate) fn hears(self, kind: NoticeKind, event: Option<Event>) -> bool {
        match self {
            Self::Words => {
                NoticeKind::WORDS.contains(&kind)
                    || (kind == NoticeKind::Channel && event == Some(Event::Wrote))
            }
            Self::Front => lane(kind, event) == Lane::Front,
        }
    }

    /// Whether `notice` is one.
    pub(crate) fn of(self, notice: &NewNotice) -> bool {
        self.hears(notice.kind, event_in(notice))
    }

    /// The kinds every notice of is one, as kept.
    pub(crate) fn kinds(self) -> Vec<&'static str> {
        NoticeKind::TEXTS
            .iter()
            .filter_map(|text| NoticeKind::parse(text).ok())
            .filter(|&kind| self.hears(kind, None))
            .map(NoticeKind::as_str)
            .collect()
    }

    /// The events a channel's notice tells of that are one, as kept.
    pub(crate) fn events(self) -> Vec<&'static str> {
        Event::TEXTS
            .iter()
            .filter_map(|text| Event::parse(text).ok())
            .filter(|&event| self.hears(NoticeKind::Channel, Some(event)))
            .map(Event::as_str)
            .collect()
    }
}

/// The most notices one round is given, and the most of their text: the
/// rest wait for the next round. A session's turn is its card, so the
/// bound on their text is a safety net.
pub const ROUND_NOTICES: usize = 40;
pub const ROUND_CHARS: usize = 48_000;

const HEAD: &str = "[Notices since your last look, oldest first]";
/// What is said beside the person's words said aloud, and of no others: how a
/// turn that starts on them answers is said to it apart
/// ([`crate::turn_loop::voice_mode_directive`]). Which of its words reach
/// them is said first of the round ([`REPLYING`], [`TELLING`]). Their phone
/// says of a fenced block or a table only that it is in the chat, and nothing
/// of an image.
const ALOUD: &str = "\n(They hear your answer to this: every word of yours that reaches them \
     is read to them, so tell them nothing twice. A code block, a table, a diagram or an image \
     isn't read out, at most that it is in the chat: write each whole all the same, and say in a \
     sentence what matters in it.)";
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

/// What the notice `seq`, given to a running turn in the result of a call,
/// is known by in it.
pub fn heard_as(seq: i64) -> String {
    format!("{GIVEN}heard:{seq}")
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

/// Whether `n` is the person's words, said aloud.
fn aloud(n: &Notice) -> bool {
    n.notice.kind == NoticeKind::Person && n.notice.source == SPOKEN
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
            let (said, aloud) = match aloud(n) {
                true => ("spoke", ALOUD),
                false => ("wrote", ""),
            };
            let handle = ask_handle(n)
                .map(|h| format!("\n(On your work list as ask {h}.)"))
                .unwrap_or_default();
            let text = &n.notice.text;
            (
                format!("{number}. {at} · the person {said} to you{again}:\n{text}{aloud}{handle}"),
                Some(aloud.len() + handle.len()),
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
    fn a_round_says_which_words_were_said_aloud() {
        let mut spoken = notice(1, NoticeKind::Person, "Is it out?", 0);
        spoken.notice.source = SPOKEN.into();
        let typed = notice(2, NoticeKind::Person, "And the docs?", 0);
        let (said, words) = laid_out(None, &[spoken.clone(), typed], chrono_tz::UTC);
        let aloud = format!("the person spoke to you:\nIs it out?{ALOUD}");
        assert!(said.contains(&aloud), "{said}");
        assert!(
            said.contains("the person wrote to you:\nAnd the docs?"),
            "{said}"
        );
        assert_eq!(said.matches(ALOUD).count(), 1);
        for told in [
            "every word of yours that reaches them is read to them, so tell them nothing twice",
            "an image isn't read out, at most that it is in the chat",
        ] {
            assert!(said.contains(told), "{told}");
        }
        let placed: Vec<&str> = words
            .iter()
            .map(|w| &said[w.within(&said).unwrap()])
            .collect();
        assert_eq!(
            placed,
            ["And the docs?", "Is it out?"],
            "what is said beside them is none of their words"
        );
        let ended = notice(3, NoticeKind::TurnEnd, "Ticket 3 finished.", 0);
        let (mixed, _) = laid_out(None, &[spoken, ended], chrono_tz::UTC);
        assert!(mixed.contains(TELLING) && mixed.contains(ALOUD), "{mixed}");
        assert!(
            !ALOUD.contains("end this turn"),
            "what reaches them is said first of the round alone"
        );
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
    fn main_hears_only_the_person_s_lane_and_watch_every_other_notice() {
        use NoticeKind as K;
        let kinds = [
            (K::Person, Lane::Front),
            (K::PersonElsewhere, Lane::Front),
            (K::Preference, Lane::Front),
            (K::Limit, Lane::Front),
            (K::Draft, Lane::Front),
            (K::CarryOn, Lane::Front),
            (K::TurnEnd, Lane::Watch),
            (K::Asked, Lane::Watch),
            (K::Request, Lane::Watch),
            (K::Failed, Lane::Watch),
            (K::Delivery, Lane::Watch),
            (K::WatchEnd, Lane::Watch),
            (K::Handed, Lane::Watch),
            (K::Due, Lane::Watch),
            (K::Quiet, Lane::Watch),
            (K::Roundup, Lane::Watch),
            (K::Plan, Lane::Watch),
            (K::Talk, Lane::Watch),
            (K::Channel, Lane::Watch),
        ];
        assert_eq!(
            kinds.len(),
            NoticeKind::TEXTS.len(),
            "every kind has its row"
        );
        for (kind, lane_of_it) in kinds {
            assert_eq!(lane(kind, None), lane_of_it, "{kind:?}");
        }
        let events = [
            (Event::Wrote, Lane::Front),
            (Event::Opened, Lane::Watch),
            (Event::Needs, Lane::Watch),
            (Event::Told, Lane::Watch),
            (Event::Closed, Lane::Watch),
            (Event::Failing, Lane::Watch),
            (Event::Says, Lane::Watch),
            (Event::Off, Lane::Watch),
            (Event::Blocked, Lane::Watch),
            (Event::Followed, Lane::Watch),
            (Event::Answered, Lane::Watch),
            (Event::Notes, Lane::Watch),
            (Event::Unheard, Lane::Watch),
        ];
        assert_eq!(events.len(), Event::TEXTS.len(), "every event has its row");
        for (event, lane_of_it) in events {
            assert_eq!(lane(K::Channel, Some(event)), lane_of_it, "{event:?}");
        }
        assert_eq!(
            Heard::Front.kinds(),
            [
                "person_elsewhere",
                "limit",
                "person",
                "preference",
                "carry_on",
                "draft"
            ]
        );
        assert_eq!(Heard::Front.events(), ["wrote"]);
        assert_eq!(Heard::Words.kinds(), ["person_elsewhere", "person"]);
        assert_eq!(Heard::Words.events(), ["wrote"]);

        let of = |kind, dedupe: &str| NewNotice {
            dedupe: dedupe.into(),
            kind,
            ..notice(1, K::TurnEnd, "", 0).notice
        };
        let child = Uuid::new_v4();
        assert_eq!(
            lane_of(&of(K::Channel, &format!("channel:{child}:wrote:dm:m1"))),
            Lane::Front,
            "the person's words a child can't answer are main's"
        );
        assert_eq!(
            lane_of(&of(K::Channel, &format!("channel:{child}:tell_main:k"))),
            Lane::Watch
        );
        assert_eq!(lane_of(&of(K::Channel, "channels-retired:x")), Lane::Watch);
        let wrote = of(K::Channel, &format!("channel:{child}:wrote:dm:m1"));
        assert!(Heard::Words.of(&wrote) && Heard::Front.of(&wrote));
        assert!(Heard::Front.of(&of(K::Limit, "limit:1")));
        assert!(!Heard::Words.of(&of(K::Limit, "limit:1")));
        assert!(!Heard::Front.of(&of(K::TurnEnd, "t:1")));
        assert_eq!(
            lane_of(&of(K::TurnEnd, &format!("channel:{child}:wrote:k"))),
            Lane::Watch,
            "only a channel's notice tells of an event"
        );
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
