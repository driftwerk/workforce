//! Free time: the gaps in busy time, within working hours, long enough.

use chrono::{DateTime, Datelike, Duration, NaiveTime, Timelike, Utc, Weekday};
use serde::Serialize;

use super::when::Window;

/// What free time is wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wanted {
    pub minutes: i64,
    pub day_start: NaiveTime,
    pub day_end: NaiveTime,
    pub weekends: bool,
}

impl Default for Wanted {
    fn default() -> Self {
        Self {
            minutes: 60,
            day_start: NaiveTime::from_hms_opt(9, 0, 0).unwrap_or(NaiveTime::MIN),
            day_end: NaiveTime::from_hms_opt(17, 0, 0).unwrap_or(NaiveTime::MIN),
            weekends: false,
        }
    }
}

impl Wanted {
    pub fn checked(self) -> Result<Self, String> {
        if !(5..=24 * 60).contains(&self.minutes) {
            return Err("Ask for free time of 5 minutes to a day.".into());
        }
        if self.day_end <= self.day_start {
            return Err("The working day has to end after it starts.".into());
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Slot {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

/// `busy` merged into one sorted list of spans that don't touch.
fn merged(mut busy: Vec<(DateTime<Utc>, DateTime<Utc>)>) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    busy.retain(|(s, e)| e > s);
    busy.sort();
    busy.into_iter().fold(Vec::new(), |mut out, (s, e)| {
        match out.last_mut() {
            Some((_, last)) if s <= *last => *last = (*last).max(e),
            _ => out.push((s, e)),
        }
        out
    })
}

/// `at` moved on to the next quarter hour, unless it is on one.
fn quarter(at: DateTime<Utc>) -> DateTime<Utc> {
    let past = i64::from(at.minute() % 15) * 60 + i64::from(at.second());
    let at = at - Duration::nanoseconds(i64::from(at.nanosecond()));
    match past {
        0 => at,
        past => at + Duration::seconds(15 * 60 - past),
    }
}

/// The free slots of at least `wanted.minutes` in `window`, in working
/// hours of `window.zone`, outside every span of `busy`.
pub fn find(
    busy: Vec<(DateTime<Utc>, DateTime<Utc>)>,
    window: &Window,
    wanted: Wanted,
) -> Vec<Slot> {
    let busy = merged(busy);
    let least = Duration::minutes(wanted.minutes);
    window
        .days()
        .filter(|d| wanted.weekends || !matches!(d.weekday(), Weekday::Sat | Weekday::Sun))
        .flat_map(|day| {
            let open = window.zone.at(day, wanted.day_start).max(window.from);
            let close = window.zone.at(day, wanted.day_end).min(window.to);
            let edges: Vec<(DateTime<Utc>, DateTime<Utc>)> = busy
                .iter()
                .filter(|(s, e)| *s < close && *e > open)
                .copied()
                .collect();
            let starts = std::iter::once(open).chain(edges.iter().map(|(_, e)| *e));
            let ends = edges.iter().map(|(s, _)| *s).chain(std::iter::once(close));
            starts
                .zip(ends)
                .map(|(s, e)| (quarter(s.max(open)), e.min(close)))
                .filter(|(s, e)| *e - *s >= least)
                .map(|(start, end)| Slot { start, end })
                .collect::<Vec<_>>()
        })
        .collect()
}
