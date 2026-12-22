//! When an item of the person's Needs you list reminds them again (DW-972
//! §4.2): what holds up work, slowing down (an hour, three, eight, a day,
//! then every two days), never in their quiet hours, and folded into their
//! morning roundup when that comes within the hour; what they snoozed,
//! once it wakes.

use chrono::{DateTime, Duration, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use workforce_common::oversight::{Cadence, Route};

use super::blocks;
use crate::open_item::{OpenItem, OpenState};
use crate::update_cadence::in_quiet;

/// The waits between an item's reminders: the first an hour after its
/// popup, the last repeated.
pub const NUDGE_GAPS: [Duration; 5] = [
    Duration::hours(1),
    Duration::hours(2),
    Duration::hours(5),
    Duration::hours(16),
    Duration::hours(48),
];

/// How soon before the morning roundup a reminder folds into it.
pub const ROUNDUP_FOLDS: Duration = Duration::hours(1);

/// What a reminder due now does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NudgeStep {
    /// A popup now.
    pub pops: bool,
    /// It counts as one of the item's reminders.
    pub counted: bool,
    /// When the item is looked at again.
    pub next: Option<DateTime<Utc>>,
}

/// `local` on `day`, in `tz`: the earliest instant it names, or the one
/// read as UTC when the clock skips it.
fn at_local(tz: &Tz, day: chrono::NaiveDate, time: NaiveTime) -> DateTime<Utc> {
    let local = day.and_time(time);
    tz.from_local_datetime(&local)
        .earliest()
        .unwrap_or_else(|| tz.from_utc_datetime(&local))
        .with_timezone(&Utc)
}

/// `at`, or the end of `quiet` (local in `tz`) when `at` falls inside it.
pub fn out_of_quiet(
    at: DateTime<Utc>,
    quiet: Option<((u32, u32), (u32, u32))>,
    tz: &Tz,
) -> DateTime<Utc> {
    let local = at.with_timezone(tz);
    match quiet.filter(|_| in_quiet(quiet, local.time())) {
        Some((_, (uh, um))) => {
            let until = NaiveTime::from_hms_opt(uh, um, 0).unwrap_or(NaiveTime::MIN);
            let day = match local.time() < until {
                true => local.date_naive(),
                false => local.date_naive() + Duration::days(1),
            };
            at_local(tz, day, until)
        }
        None => at,
    }
}

/// When reminder `n` (the first is 0) after `from` comes, by `c`'s quiet
/// hours in `tz`.
pub fn nudge_at(n: i32, c: &Cadence, tz: &Tz, from: DateTime<Utc>) -> DateTime<Utc> {
    let gap = NUDGE_GAPS[usize::try_from(n).unwrap_or(0).min(NUDGE_GAPS.len() - 1)];
    out_of_quiet(from + gap, c.quiet_hours, tz)
}

/// When `item` should first be looked at, with nothing planned for it, its
/// source as loud as `loudness`, at `now`: none unless it pops up, its card
/// is in the DM, and it holds up work or is snoozed.
pub fn planned(
    item: &OpenItem,
    loudness: Route,
    c: &Cadence,
    tz: &Tz,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if item.needs.is_none()
        || item.state == OpenState::Closed
        || item.anchor.is_none()
        || loudness != Route::RightAway
    {
        return None;
    }
    match item.snoozed_until {
        Some(until) if until > now => Some(until),
        _ if blocks(item) => Some(nudge_at(item.nudges, c, tz, now)),
        _ => None,
    }
}

/// Whether the morning roundup of `c`, in `tz`, comes within
/// [`ROUNDUP_FOLDS`] after `now`.
fn roundup_soon(c: &Cadence, tz: &Tz, now: DateTime<Utc>) -> bool {
    let Some((h, m)) = c.needs_you_roundup else {
        return false;
    };
    let Some(time) = NaiveTime::from_hms_opt(h, m, 0) else {
        return false;
    };
    let today = now.with_timezone(tz).date_naive();
    [today, today + Duration::days(1)]
        .into_iter()
        .map(|day| at_local(tz, day, time))
        .any(|at| at >= now && at - now <= ROUNDUP_FOLDS)
}

/// What `item`, taken as due at `now`, does: its source as loud as
/// `loudness`, by `c` in `tz`.
pub fn nudge_step(
    item: &OpenItem,
    loudness: Route,
    c: &Cadence,
    tz: &Tz,
    now: DateTime<Utc>,
) -> NudgeStep {
    let rest = |next| NudgeStep {
        pops: false,
        counted: false,
        next,
    };
    if let Some(until) = item.snoozed_until.filter(|u| *u > now) {
        return rest(Some(until));
    }
    let woke = item.snoozed_until.is_some();
    let blocking = blocks(item);
    if loudness != Route::RightAway || !(blocking || woke) {
        return rest(None);
    }
    if in_quiet(c.quiet_hours, now.with_timezone(tz).time()) {
        return rest(Some(out_of_quiet(now, c.quiet_hours, tz)));
    }
    let next = blocking.then(|| nudge_at(item.nudges + 1, c, tz, now));
    NudgeStep {
        pops: !roundup_soon(c, tz, now),
        counted: true,
        next,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::needs_you::{test_item, NeedsKind};

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn london() -> Tz {
        "Europe/London".parse().unwrap()
    }

    fn cadence() -> Cadence {
        Cadence {
            quiet_hours: Some(((22, 0), (7, 0))),
            needs_you_roundup: Some((8, 30)),
            ..Cadence::default()
        }
    }

    fn item(blocking: bool) -> OpenItem {
        let mut i = test_item(Some(match blocking {
            true => NeedsKind::Decision,
            false => NeedsKind::Followup,
        }));
        i.holding_up = blocking.then(|| "The erasure session waits on your answer.".into());
        i.anchor = Some("m1".into());
        i
    }

    #[test]
    fn reminders_slow_down_and_repeat_every_two_days() {
        let c = Cadence {
            quiet_hours: None,
            ..cadence()
        };
        let from = utc("2026-07-15T10:00:00Z");
        let hours: Vec<i64> = (0..7)
            .map(|n| (nudge_at(n, &c, &london(), from) - from).num_hours())
            .collect();
        assert_eq!(hours, vec![1, 2, 5, 16, 48, 48, 48]);
    }

    #[test]
    fn a_reminder_in_the_quiet_hours_waits_for_their_end() {
        let tz = london();
        let q = Some(((22, 0), (7, 0)));
        assert_eq!(
            out_of_quiet(utc("2026-07-15T22:30:00Z"), q, &tz),
            utc("2026-07-16T06:00:00Z"),
            "over midnight, BST"
        );
        assert_eq!(
            out_of_quiet(utc("2026-07-16T03:00:00Z"), q, &tz),
            utc("2026-07-16T06:00:00Z"),
            "after midnight, the same morning"
        );
        assert_eq!(
            out_of_quiet(utc("2026-07-16T12:00:00Z"), q, &tz),
            utc("2026-07-16T12:00:00Z")
        );
        let lunch = Some(((12, 0), (13, 30)));
        assert_eq!(
            out_of_quiet(utc("2026-12-16T12:10:00Z"), lunch, &tz),
            utc("2026-12-16T13:30:00Z"),
            "quiet hours within a day"
        );
        let spring = Some(((0, 30), (1, 30)));
        assert_eq!(
            out_of_quiet(utc("2026-03-29T00:45:00Z"), spring, &tz),
            utc("2026-03-29T01:30:00Z"),
            "an end the clock skips is read as UTC"
        );
    }

    #[test]
    fn only_a_popped_up_item_in_the_dm_that_blocks_or_is_snoozed_is_planned() {
        let (c, tz) = (cadence(), london());
        let now = utc("2026-07-15T10:00:00Z");
        assert_eq!(
            planned(&item(true), Route::RightAway, &c, &tz, now),
            Some(now + Duration::hours(1))
        );
        assert_eq!(planned(&item(false), Route::RightAway, &c, &tz, now), None);
        for loud in [Route::Roundup, Route::Ask] {
            assert_eq!(planned(&item(true), loud, &c, &tz, now), None);
        }
        let unanchored = OpenItem {
            anchor: None,
            ..item(true)
        };
        assert_eq!(planned(&unanchored, Route::RightAway, &c, &tz, now), None);
        let snoozed = OpenItem {
            snoozed_until: Some(now + Duration::days(1)),
            ..item(false)
        };
        assert_eq!(
            planned(&snoozed, Route::RightAway, &c, &tz, now),
            snoozed.snoozed_until
        );
    }

    #[test]
    fn each_kind_of_due_item_steps_as_it_should() {
        let (c, tz) = (cadence(), london());
        let noon = utc("2026-07-15T11:00:00Z");
        assert_eq!(
            nudge_step(&item(true), Route::RightAway, &c, &tz, noon),
            NudgeStep {
                pops: true,
                counted: true,
                next: Some(noon + Duration::hours(2))
            }
        );
        let snoozed = OpenItem {
            snoozed_until: Some(noon + Duration::hours(1)),
            ..item(true)
        };
        assert_eq!(
            nudge_step(&snoozed, Route::RightAway, &c, &tz, noon),
            NudgeStep {
                pops: false,
                counted: false,
                next: snoozed.snoozed_until
            }
        );
        let woke = OpenItem {
            snoozed_until: Some(noon),
            ..item(false)
        };
        assert_eq!(
            nudge_step(&woke, Route::RightAway, &c, &tz, noon),
            NudgeStep {
                pops: true,
                counted: true,
                next: None
            },
            "a follow-up pops once as it wakes"
        );
        assert_eq!(
            nudge_step(&item(false), Route::RightAway, &c, &tz, noon).next,
            None
        );
        assert!(!nudge_step(&item(true), Route::Roundup, &c, &tz, noon).pops);
        let night = utc("2026-07-15T22:00:00Z");
        let quiet_too = Cadence {
            quiet_needs_you: true,
            ..c
        };
        assert_eq!(
            nudge_step(&item(true), Route::RightAway, &quiet_too, &tz, night),
            NudgeStep {
                pops: false,
                counted: false,
                next: Some(utc("2026-07-16T06:00:00Z"))
            },
            "reminders wait out the quiet hours whatever quiet_needs_you says"
        );
        let before_roundup = utc("2026-07-16T07:00:00Z");
        assert_eq!(
            nudge_step(&item(true), Route::RightAway, &c, &tz, before_roundup),
            NudgeStep {
                pops: false,
                counted: true,
                next: Some(before_roundup + Duration::hours(2))
            },
            "within the hour before the roundup it folds into it"
        );
        let no_roundup = Cadence {
            needs_you_roundup: None,
            ..c
        };
        assert!(
            nudge_step(
                &item(true),
                Route::RightAway,
                &no_roundup,
                &tz,
                before_roundup
            )
            .pops
        );
    }
}
