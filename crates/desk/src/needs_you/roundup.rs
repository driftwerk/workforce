//! The morning roundup of the person's Needs you list (DW-972 §4.4): once a
//! day, at their time, what waits on them, work it holds up first, and what
//! was done without them since the last.

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use chrono_tz::Tz;
use uuid::Uuid;
use workforce_common::oversight::Cadence;

use super::{at_local, out_of_quiet, NeedsItem};

/// How long after its time a morning roundup may still come: a hub down
/// through it skips the day rather than say good morning at teatime.
pub const ROUNDUP_GRACE: Duration = Duration::hours(3);

/// What was done without the person since the last roundup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Done {
    /// Pull requests their boss's work merged.
    pub merged: usize,
    /// Its other work finished.
    pub finished: usize,
    /// What waited on them that settled without them.
    pub settled: usize,
}

/// A morning roundup as it is posted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roundup {
    /// What its popup says: "4 things need you today".
    pub title: String,
    /// What its popup says under the title: each item's title (who a
    /// private one is from), else what was done.
    pub body: String,
    /// The message, in plain words for any reader.
    pub text: String,
    /// The items it lists, in order, which Desk draws as rows.
    pub ids: Vec<Uuid>,
}

/// When `c`'s morning roundup of local `day` comes, in `tz`: at its time,
/// or at the end of the quiet hours that time falls in.
pub fn roundup_at(c: &Cadence, tz: &Tz, day: NaiveDate) -> Option<DateTime<Utc>> {
    let (h, m) = c.needs_you_roundup?;
    let time = NaiveTime::from_hms_opt(h, m, 0)?;
    Some(out_of_quiet(at_local(tz, day, time), c.quiet_hours, tz))
}

/// The day and time of `c`'s morning roundup (in `tz`) that is due at
/// `now`: from when it comes until [`ROUNDUP_GRACE`] after, past midnight
/// too.
pub fn roundup_due(c: &Cadence, tz: &Tz, now: DateTime<Utc>) -> Option<(NaiveDate, DateTime<Utc>)> {
    let today = now.with_timezone(tz).date_naive();
    [today, today - Duration::days(1)]
        .into_iter()
        .filter_map(|day| roundup_at(c, tz, day).map(|at| (day, at)))
        .find(|(_, at)| *at <= now && now - *at < ROUNDUP_GRACE)
}

/// `n` of `one`, said with its count: "1 thing", "3 things".
fn counted(n: usize, one: &str, many: &str) -> String {
    match n {
        1 => format!("1 {one}"),
        _ => format!("{n} {many}"),
    }
}

/// What was done, in words: none when nothing was.
fn done_line(d: Done) -> Option<String> {
    let parts: Vec<String> = [
        (d.merged, "pull request merged", "pull requests merged"),
        (
            d.finished,
            "other piece of work finished",
            "other pieces of work finished",
        ),
        (
            d.settled,
            "question settled itself",
            "questions settled themselves",
        ),
    ]
    .into_iter()
    .filter(|(n, ..)| *n > 0)
    .map(|(n, one, many)| counted(n, one, many))
    .collect();
    (!parts.is_empty()).then(|| format!("Done since yesterday without you: {}.", parts.join(", ")))
}

/// The roundup of `open` (the items that wait, in the list's order) and
/// `done`: none when nothing waits and nothing was done.
pub fn roundup_words(open: &[NeedsItem], done: Done) -> Option<Roundup> {
    let done = done_line(done);
    if open.is_empty() && done.is_none() {
        return None;
    }
    let blocking = open.iter().filter(|n| n.blocking).count();
    let title = match open.len() {
        0 => "Nothing needs you today".to_string(),
        1 => "1 thing needs you today".to_string(),
        n => format!("{n} things need you today"),
    };
    let holding = match (open.len(), blocking) {
        (_, 0) => String::new(),
        (1, _) => ", and it is holding up work".into(),
        (_, 1) => ", 1 of them is holding up work".into(),
        (_, b) => format!(", {b} of them are holding up work"),
    };
    let headline = format!("**Good morning. {title}{holding}.**");
    let lines = open.iter().map(|n| format!("- {}", n.title));
    let body = match open.is_empty() {
        true => done.clone().unwrap_or_default(),
        false => open
            .iter()
            .map(NeedsItem::outside_title)
            .collect::<Vec<_>>()
            .join(" · "),
    };
    let text = std::iter::once(headline)
        .chain((!open.is_empty()).then(|| lines.collect::<Vec<_>>().join("\n")))
        .chain(done)
        .collect::<Vec<_>>()
        .join("\n\n");
    Some(Roundup {
        title,
        body,
        text,
        ids: open.iter().map(|n| n.id).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::needs_you::{needs_item, test_item, NeedsKind};

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn need(title: &str, blocking: bool) -> NeedsItem {
        let mut i = test_item(Some(NeedsKind::Decision));
        i.text = title.into();
        i.holding_up = blocking.then(|| "A session waits.".into());
        needs_item(&i, false, Utc::now()).unwrap()
    }

    fn at(roundup: Option<(u32, u32)>, quiet: Option<((u32, u32), (u32, u32))>) -> Cadence {
        Cadence {
            needs_you_roundup: roundup,
            quiet_hours: quiet,
            ..Cadence::default()
        }
    }

    #[test]
    fn the_roundup_is_due_from_its_time_for_three_hours() {
        let tz: Tz = "Europe/London".parse().unwrap();
        let c = at(Some((8, 30)), Some(((22, 0), (7, 0))));
        let day = NaiveDate::from_ymd_opt(2026, 7, 15).unwrap();
        assert_eq!(roundup_due(&c, &tz, utc("2026-07-15T07:29:00Z")), None);
        assert_eq!(
            roundup_due(&c, &tz, utc("2026-07-15T07:30:00Z")),
            Some((day, utc("2026-07-15T07:30:00Z")))
        );
        assert!(roundup_due(&c, &tz, utc("2026-07-15T10:29:00Z")).is_some());
        assert_eq!(roundup_due(&c, &tz, utc("2026-07-15T10:30:00Z")), None);
        assert_eq!(
            roundup_due(&at(None, None), &tz, utc("2026-07-15T08:00:00Z")),
            None
        );
        assert_eq!(
            roundup_due(&c, &tz, utc("2026-10-25T08:45:00Z")).map(|(_, at)| at),
            Some(utc("2026-10-25T08:30:00Z")),
            "the day the clocks go back, 08:30 is GMT"
        );
    }

    #[test]
    fn a_roundup_in_the_quiet_hours_waits_for_their_end_and_late_ones_run_past_midnight() {
        let tz: Tz = "Europe/London".parse().unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 7, 15).unwrap();
        let early = at(Some((8, 30)), Some(((22, 0), (9, 0))));
        assert_eq!(roundup_due(&early, &tz, utc("2026-07-15T07:45:00Z")), None);
        assert_eq!(
            roundup_due(&early, &tz, utc("2026-07-15T08:00:00Z")),
            Some((day, utc("2026-07-15T08:00:00Z"))),
            "at 09:00 BST, as the quiet hours end"
        );
        let late = at(Some((23, 0)), None);
        assert_eq!(
            roundup_due(&late, &tz, utc("2026-07-15T23:30:00Z")),
            Some((day, utc("2026-07-15T22:00:00Z"))),
            "half past midnight is still the day before's"
        );
    }

    #[test]
    fn the_roundup_says_what_waits_blocking_first_and_what_was_done() {
        let open = vec![
            need("Erase for good?", true),
            need("Which fix?", true),
            need("Test the apps", false),
        ];
        let r = roundup_words(
            &open,
            Done {
                merged: 3,
                finished: 1,
                settled: 2,
            },
        )
        .unwrap();
        assert_eq!(r.title, "3 things need you today");
        assert_eq!(r.body, "Erase for good? · Which fix? · Test the apps");
        assert_eq!(
            r.text,
            "**Good morning. 3 things need you today, 2 of them are holding up work.**\n\n- Erase for good?\n- Which fix?\n- Test the apps\n\nDone since yesterday without you: 3 pull requests merged, 1 other piece of work finished, 2 questions settled themselves."
        );
        assert_eq!(r.ids, open.iter().map(|n| n.id).collect::<Vec<_>>());
    }

    #[test]
    fn each_shape_of_morning_reads_plainly() {
        let one = roundup_words(&[need("Erase for good?", true)], Done::default()).unwrap();
        assert_eq!(
            one.text,
            "**Good morning. 1 thing needs you today, and it is holding up work.**\n\n- Erase for good?"
        );
        let calm = roundup_words(
            &[need("Test the apps", false), need("Reply", false)],
            Done::default(),
        )
        .unwrap();
        assert!(calm
            .text
            .starts_with("**Good morning. 2 things need you today.**"));
        let some = roundup_words(&[need("A", true), need("B", false)], Done::default()).unwrap();
        assert!(some.text.contains(", 1 of them is holding up work."));
        let quiet = roundup_words(
            &[],
            Done {
                merged: 1,
                ..Done::default()
            },
        )
        .unwrap();
        assert_eq!(quiet.title, "Nothing needs you today");
        assert_eq!(
            quiet.body,
            "Done since yesterday without you: 1 pull request merged."
        );
        assert_eq!(
            quiet.text,
            "**Good morning. Nothing needs you today.**\n\nDone since yesterday without you: 1 pull request merged."
        );
        assert_eq!(roundup_words(&[], Done::default()), None);
    }

    #[test]
    fn a_private_item_is_named_by_who_it_is_from_where_the_roundup_leaves_desk() {
        let mut mail = test_item(Some(NeedsKind::Email));
        mail.text = "Can you sign the lease by Friday?".into();
        mail.source = Some("Email from Ann Lee".into());
        let mail = needs_item(&mail, false, Utc::now()).unwrap();
        let r = roundup_words(&[need("Which fix?", true), mail], Done::default()).unwrap();
        assert_eq!(r.body, "Which fix? · Email from Ann Lee");
        assert!(
            r.text.contains("- Can you sign the lease by Friday?"),
            "Desk's own DM says it"
        );
    }
}
