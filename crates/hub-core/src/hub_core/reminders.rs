//! A reminder as the person sets it in Desk: when it is due on their own
//! clock, how long before that it goes off, and how it repeats, one of them
//! being each time one of their scheduled jobs finishes. The job keeps
//! these terms ([`super::schedules::ScheduledJob::reminder`]) so the form
//! opens again as it was saved, and runs on the schedule they make.

use chrono::{DateTime, Datelike, Duration, LocalResult, NaiveDateTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use workforce_core::alarm::Alarm;

use super::schedules::{next_run_time, Schedule};

/// How long before it is due a reminder may go off, in minutes.
pub const EARLY_MINUTES: [u32; 3] = [0, 5, 15];

/// The longest a reminder's title may be.
pub const MAX_TITLE_CHARS: usize = 200;

/// The longest a reminder's note may be.
pub const MAX_NOTE_CHARS: usize = 4000;

/// How a reminder repeats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Repeat {
    Once,
    Daily,
    /// Monday to Friday.
    Weekdays,
    /// On the weekday it first goes off.
    Weekly,
    /// Each time the scheduled job `job` (its id) finishes a run, whichever
    /// agent runs it.
    AfterJob {
        job: String,
    },
}

/// A reminder's terms, as the person set them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReminderPlan {
    /// When it is due, on the person's clock (`2026-12-16T17:30:00`).
    pub starts: NaiveDateTime,
    /// The person's IANA timezone, which `starts` is read in.
    pub timezone: String,
    /// How many minutes before it is due it goes off: one of
    /// [`EARLY_MINUTES`]. A reminder that follows a job goes off as the job
    /// finishes.
    #[serde(default)]
    pub early_minutes: u32,
    pub repeat: Repeat,
}

impl ReminderPlan {
    /// Why it can't be kept as it is, in words the person can act on.
    pub fn check(&self) -> Result<(), String> {
        self.tz()?;
        if !EARLY_MINUTES.contains(&self.early_minutes) {
            return Err("'early_minutes' must be 0, 5 or 15".into());
        }
        if let Repeat::AfterJob { job } = &self.repeat {
            if job.trim().is_empty() {
                return Err("Pick the scheduled job it follows".into());
            }
        }
        Ok(())
    }

    /// The scheduled job it follows, if it follows one.
    pub fn after_job(&self) -> Option<&str> {
        match &self.repeat {
            Repeat::AfterJob { job } => Some(job),
            _ => None,
        }
    }

    fn tz(&self) -> Result<Tz, String> {
        self.timezone
            .parse::<Tz>()
            .map_err(|_| format!("Unknown timezone '{}'", self.timezone))
    }

    /// When it goes off, on the person's clock: its lead before it is due.
    fn goes_off(&self) -> NaiveDateTime {
        self.starts - Duration::minutes(i64::from(self.early_minutes))
    }

    /// The schedule its terms make: a time for one that goes off once, a
    /// cron in the person's timezone for one that repeats. One that follows
    /// a job is never due by the clock, only when the job finishes, so it
    /// keeps the instant it was made at.
    pub fn schedule(&self, now: DateTime<Utc>) -> Result<Schedule, String> {
        self.check()?;
        let tz = self.tz()?;
        let off = self.goes_off();
        // What day of the week a repeat that falls on the day before it is
        // due (just after midnight, early) goes off on.
        let shift = (off.date() - self.starts.date()).num_days();
        let on = |days: &[u32]| {
            let mut days: Vec<u32> = days
                .iter()
                .map(|d| (i64::from(*d) + shift).rem_euclid(7) as u32)
                .collect();
            days.sort_unstable();
            days.iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        };
        let cron = |days: &str| Schedule::Cron {
            expr: format!("{} {} * * {days}", off.minute(), off.hour()),
            tz: Some(self.timezone.clone()),
        };
        Ok(match &self.repeat {
            Repeat::Once => Schedule::At {
                at: instant(tz, off),
            },
            Repeat::Daily => cron("*"),
            Repeat::Weekdays => cron(&on(&[1, 2, 3, 4, 5])),
            Repeat::Weekly => cron(&off.weekday().num_days_from_sunday().to_string()),
            Repeat::AfterJob { .. } => Schedule::At { at: now },
        })
    }

    /// When it first goes off after `now`: never before it starts, so one
    /// that repeats from next week does not go off tomorrow. None for one
    /// that follows a job, and for one that went off once already.
    pub fn first_run(&self, now: DateTime<Utc>, default_tz: Tz) -> Option<DateTime<Utc>> {
        if self.after_job().is_some() {
            return None;
        }
        let schedule = self.schedule(now).ok()?;
        let from = instant(self.tz().ok()?, self.goes_off()) - Duration::seconds(1);
        next_run_time(&schedule, &now.max(from), default_tz)
    }
}

/// A reminder as Desk saves it: what it says, its terms, and how it rings
/// in place of its agent's own settings.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Reminder {
    pub title: String,
    #[serde(default)]
    pub note: String,
    #[serde(flatten)]
    pub plan: ReminderPlan,
    #[serde(default, deserialize_with = "Alarm::deserialize_optional")]
    pub alarm: Option<Alarm>,
}

impl Reminder {
    /// Why it can't be kept as it is, in words the person can act on.
    pub fn check(&self) -> Result<(), String> {
        let title = self.title.trim();
        if title.is_empty() {
            return Err("Give the reminder a title".into());
        }
        if title.chars().count() > MAX_TITLE_CHARS || title.contains('\n') {
            return Err(format!(
                "The title must be one line of at most {MAX_TITLE_CHARS} characters"
            ));
        }
        if self.note.trim().chars().count() > MAX_NOTE_CHARS {
            return Err(format!(
                "The note must be at most {MAX_NOTE_CHARS} characters"
            ));
        }
        self.plan.check()?;
        self.alarm.as_ref().map_or(Ok(()), Alarm::check)
    }

    /// What it says when it goes off: its title on the first line, its note
    /// after, as Desk reads a reminder back into the two.
    pub fn text(&self) -> String {
        match self.note.trim() {
            "" => self.title.trim().to_string(),
            note => format!("{}\n{note}", self.title.trim()),
        }
    }
}

/// `local` on `tz`'s clock as an instant: the earlier of an hour the clocks
/// pass twice, and an hour they skip read as the hour after it.
fn instant(tz: Tz, local: NaiveDateTime) -> DateTime<Utc> {
    match tz.from_local_datetime(&local) {
        LocalResult::Single(t) | LocalResult::Ambiguous(t, _) => t.with_timezone(&Utc),
        LocalResult::None => instant(tz, local + Duration::hours(1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(starts: &str, early: u32, repeat: Repeat) -> ReminderPlan {
        ReminderPlan {
            starts: starts.parse().unwrap(),
            timezone: "Europe/London".into(),
            early_minutes: early,
            repeat,
        }
    }

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn cron_of(p: &ReminderPlan) -> String {
        match p.schedule(Utc::now()).unwrap() {
            Schedule::Cron { expr, tz } => {
                assert_eq!(tz.as_deref(), Some("Europe/London"));
                expr
            }
            other => panic!("not a cron: {other:?}"),
        }
    }

    #[test]
    fn once_goes_off_at_its_time_or_its_lead_before() {
        let now = utc("2026-12-16T09:00:00Z");
        for (early, at) in [
            (0, "2026-12-16T17:30:00Z"),
            (5, "2026-12-16T17:25:00Z"),
            (15, "2026-12-16T17:15:00Z"),
        ] {
            let p = plan("2026-12-16T17:30:00", early, Repeat::Once);
            assert_eq!(p.schedule(now).unwrap(), Schedule::At { at: utc(at) });
            assert_eq!(p.first_run(now, chrono_tz::UTC), Some(utc(at)));
        }
    }

    #[test]
    fn a_time_is_read_on_the_persons_clock() {
        // London is an hour ahead of UTC in summer.
        let p = plan("2026-07-01T09:00:00", 0, Repeat::Once);
        assert_eq!(
            p.schedule(Utc::now()).unwrap(),
            Schedule::At {
                at: utc("2026-07-01T08:00:00Z")
            }
        );
    }

    #[test]
    fn once_in_the_past_never_goes_off() {
        let p = plan("2026-12-16T17:30:00", 0, Repeat::Once);
        assert_eq!(
            p.first_run(utc("2026-12-17T09:00:00Z"), chrono_tz::UTC),
            None
        );
    }

    #[test]
    fn repeats_are_crons_in_the_persons_timezone() {
        // 16 Dec 2026 is a Wednesday.
        assert_eq!(
            cron_of(&plan("2026-12-16T17:30:00", 0, Repeat::Daily)),
            "30 17 * * *"
        );
        assert_eq!(
            cron_of(&plan("2026-12-16T17:30:00", 5, Repeat::Daily)),
            "25 17 * * *"
        );
        assert_eq!(
            cron_of(&plan("2026-12-16T17:30:00", 15, Repeat::Weekdays)),
            "15 17 * * 1,2,3,4,5"
        );
        assert_eq!(
            cron_of(&plan("2026-12-16T17:30:00", 0, Repeat::Weekly)),
            "30 17 * * 3"
        );
    }

    #[test]
    fn a_lead_over_midnight_goes_off_the_day_before() {
        assert_eq!(
            cron_of(&plan("2026-12-16T00:10:00", 15, Repeat::Weekdays)),
            "55 23 * * 0,1,2,3,4"
        );
        assert_eq!(
            cron_of(&plan("2026-12-16T00:10:00", 15, Repeat::Weekly)),
            "55 23 * * 2"
        );
        // Weekly goes off the day before it is due, when early takes it there.
        let p = plan("2026-12-16T00:10:00", 15, Repeat::Weekly);
        let first = p
            .first_run(utc("2026-12-01T00:00:00Z"), chrono_tz::UTC)
            .unwrap();
        assert_eq!(first, utc("2026-12-15T23:55:00Z"));
    }

    #[test]
    fn a_repeat_never_goes_off_before_it_starts() {
        let now = utc("2026-12-16T09:00:00Z");
        let daily = plan("2026-12-23T08:00:00", 0, Repeat::Daily);
        assert_eq!(
            daily.first_run(now, chrono_tz::UTC),
            Some(utc("2026-12-23T08:00:00Z"))
        );
        // 19 Dec 2026 is a Saturday: weekdays start on the Monday after.
        let weekdays = plan("2026-12-19T08:00:00", 5, Repeat::Weekdays);
        assert_eq!(
            weekdays.first_run(now, chrono_tz::UTC),
            Some(utc("2026-12-21T07:55:00Z"))
        );
        // Once it has started, the next one after now.
        let started = plan("2026-12-01T08:00:00", 0, Repeat::Daily);
        assert_eq!(
            started.first_run(now, chrono_tz::UTC),
            Some(utc("2026-12-17T08:00:00Z"))
        );
        // On the minute it starts, it goes off then.
        let today = plan("2026-12-16T09:00:00", 0, Repeat::Weekly);
        assert_eq!(
            today.first_run(utc("2026-12-16T08:59:59Z"), chrono_tz::UTC),
            Some(now)
        );
    }

    #[test]
    fn one_that_follows_a_job_waits_for_it() {
        let p = plan(
            "2026-12-16T17:30:00",
            0,
            Repeat::AfterJob { job: "j1".into() },
        );
        assert_eq!(p.after_job(), Some("j1"));
        assert_eq!(p.first_run(Utc::now(), chrono_tz::UTC), None);
        assert!(matches!(
            p.schedule(Utc::now()).unwrap(),
            Schedule::At { .. }
        ));
    }

    #[test]
    fn a_reminder_reads_as_desk_sends_it_and_says_its_title_then_note() {
        let r: Reminder = serde_json::from_value(serde_json::json!({
            "title": " Render the video ",
            "note": "In 4K.",
            "starts": "2026-12-16T17:30:00",
            "timezone": "Europe/London",
            "early_minutes": 5,
            "repeat": {"kind": "once"},
            "alarm": {"position": "center", "snoozes": 1}
        }))
        .unwrap();
        assert!(r.check().is_ok());
        assert_eq!(r.text(), "Render the video\nIn 4K.");
        assert_eq!(r.alarm.as_ref().unwrap().snoozes, Some(1));
        let bare = Reminder {
            note: " ".into(),
            alarm: None,
            ..r.clone()
        };
        assert_eq!(bare.text(), "Render the video");
        assert!(Reminder {
            title: " ".into(),
            ..r.clone()
        }
        .check()
        .is_err());
        assert!(Reminder {
            title: "a\nb".into(),
            ..r.clone()
        }
        .check()
        .is_err());
        let loud = serde_json::from_value::<Reminder>(serde_json::json!({
            "title": "t", "starts": "2026-12-16T17:30:00", "timezone": "UTC",
            "repeat": {"kind": "once"}, "alarm": {"volume": 11}
        }));
        assert!(loud.is_err());
    }

    #[test]
    fn what_it_refuses() {
        let mut p = plan("2026-12-16T17:30:00", 10, Repeat::Once);
        assert!(p.check().unwrap_err().contains("early_minutes"));
        p.early_minutes = 5;
        p.timezone = "Mars/Olympus".into();
        assert!(p.check().unwrap_err().contains("timezone"));
        let p = plan(
            "2026-12-16T17:30:00",
            0,
            Repeat::AfterJob { job: " ".into() },
        );
        assert!(p.check().is_err());
    }

    #[test]
    fn its_terms_read_as_desk_writes_them() {
        let p: ReminderPlan = serde_json::from_value(serde_json::json!({
            "starts": "2026-12-16T17:30:00",
            "timezone": "Europe/London",
            "early_minutes": 5,
            "repeat": {"kind": "after_job", "job": "j1"}
        }))
        .unwrap();
        assert_eq!(p.after_job(), Some("j1"));
        let daily: ReminderPlan = serde_json::from_value(serde_json::json!({
            "starts": "2026-12-16T17:30:00", "timezone": "UTC", "repeat": {"kind": "daily"}
        }))
        .unwrap();
        assert_eq!(daily.repeat, Repeat::Daily);
        assert_eq!(daily.early_minutes, 0);
    }
}
