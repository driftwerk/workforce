//! When something happens: a span of time, or whole days that follow
//! whoever looks at them; and the window a view or an agent asks about.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The longest window one read covers.
pub const MAX_WINDOW_DAYS: i64 = 92;

/// A time zone by its IANA name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Zone(pub Tz);

impl Zone {
    pub const UTC: Self = Self(Tz::UTC);

    pub fn name(self) -> &'static str {
        self.0.name()
    }

    /// The instant `date` at `time` begins here: the earlier of two in a
    /// repeated hour, the first after a skipped one.
    pub fn at(self, date: NaiveDate, time: NaiveTime) -> DateTime<Utc> {
        let local = date.and_time(time);
        self.0
            .from_local_datetime(&local)
            .earliest()
            .or_else(|| {
                self.0
                    .from_local_datetime(&(local + Duration::hours(1)))
                    .earliest()
            })
            .map_or_else(|| Utc.from_utc_datetime(&local), |t| t.with_timezone(&Utc))
    }

    /// The instant `date` begins here.
    pub fn midnight(self, date: NaiveDate) -> DateTime<Utc> {
        self.at(date, NaiveTime::MIN)
    }

    /// The day `at` falls on here.
    pub fn date_of(self, at: DateTime<Utc>) -> NaiveDate {
        at.with_timezone(&self.0).date_naive()
    }
}

impl FromStr for Zone {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.trim().parse::<Tz>().map(Self).map_err(|_| {
            format!("\"{s}\" isn't a time zone I know; use a name like Europe/London.")
        })
    }
}

impl fmt::Display for Zone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl Serialize for Zone {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.name())
    }
}

impl<'de> Deserialize<'de> for Zone {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// When an event happens. Whole days are floating: the 25th is the 25th
/// wherever it's seen from. `until` is the day after the last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum When {
    Timed {
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        zone: Option<Zone>,
    },
    AllDay {
        date: NaiveDate,
        until: NaiveDate,
    },
}

impl When {
    /// Why this can't be an event's time, if so.
    pub fn checked(self) -> Result<Self, String> {
        match self {
            Self::Timed { start, end, .. } if end <= start => {
                Err("An event has to end after it starts.".into())
            }
            Self::AllDay { date, until } if until <= date => {
                Err("An all-day event has to last at least a day.".into())
            }
            _ => Ok(self),
        }
    }

    pub const fn all_day(self) -> bool {
        matches!(self, Self::AllDay { .. })
    }

    /// The instant it starts, seen from `zone`, and when it ends.
    pub fn span(self, zone: Zone) -> (DateTime<Utc>, DateTime<Utc>) {
        match self {
            Self::Timed { start, end, .. } => (start, end),
            Self::AllDay { date, until } => (zone.midnight(date), zone.midnight(until)),
        }
    }

    /// Whether any of it falls within `window`.
    pub fn overlaps(self, window: &Window) -> bool {
        let (start, end) = self.span(window.zone);
        start < window.to && end > window.from
    }

    /// The original start that names one occurrence of a series: the
    /// instant, or the day at midnight UTC.
    pub fn key(self) -> DateTime<Utc> {
        match self {
            Self::Timed { start, .. } => start,
            Self::AllDay { date, .. } => Utc.from_utc_datetime(&date.and_time(NaiveTime::MIN)),
        }
    }

    /// The same length of time, starting at `key` (as [`Self::key`] names
    /// starts).
    pub fn moved_to(self, key: DateTime<Utc>) -> Self {
        match self {
            Self::Timed { start, end, zone } => Self::Timed {
                start: key,
                end: key + (end - start),
                zone,
            },
            Self::AllDay { date, until } => {
                let date_to = key.date_naive();
                Self::AllDay {
                    date: date_to,
                    until: date_to + (until - date),
                }
            }
        }
    }

    /// Its length.
    pub fn length(self) -> Duration {
        match self {
            Self::Timed { start, end, .. } => end - start,
            Self::AllDay { date, until } => until - date,
        }
    }
}

/// The stretch of time a read is about, and the zone whole days are
/// placed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub zone: Zone,
}

impl Window {
    /// The window `[from, to)` seen from `zone`, or why it can't be read.
    pub fn new(from: DateTime<Utc>, to: DateTime<Utc>, zone: Zone) -> Result<Self, String> {
        if to <= from {
            return Err("The end of the time asked about has to come after its start.".into());
        }
        if to - from > Duration::days(MAX_WINDOW_DAYS) {
            return Err(format!("Ask for at most {MAX_WINDOW_DAYS} days at a time."));
        }
        Ok(Self { from, to, zone })
    }

    /// The days it touches, the last one included.
    pub fn days(&self) -> impl Iterator<Item = NaiveDate> {
        let first = self.zone.date_of(self.from);
        let last = self.zone.date_of(self.to - Duration::nanoseconds(1));
        first.iter_days().take_while(move |d| *d <= last)
    }
}

/// A time as tools are given it: RFC3339, or a bare local date and time
/// read in `zone`.
pub fn instant(text: &str, zone: Zone) -> Result<DateTime<Utc>, String> {
    let text = text.trim();
    DateTime::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&Utc))
        .or_else(|_| {
            ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"]
                .iter()
                .find_map(|f| chrono::NaiveDateTime::parse_from_str(text, f).ok())
                .map(|local| zone.at(local.date(), local.time()))
                .ok_or(())
        })
        .or_else(|()| {
            NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .map(|d| zone.midnight(d))
                .map_err(|_| {
                    format!("\"{text}\" isn't a time I can read; use one like 2026-12-24T14:00.")
                })
        })
}

static HUB_ZONE: std::sync::OnceLock<Zone> = std::sync::OnceLock::new();

/// The zone times are read in when none is given: the hub's own setting,
/// else UTC.
pub fn hub_zone() -> Zone {
    HUB_ZONE.get().copied().unwrap_or(Zone::UTC)
}

pub(super) fn keep_hub_zone(name: Option<&str>) {
    let _ = HUB_ZONE.set(name.and_then(|n| n.parse().ok()).unwrap_or(Zone::UTC));
}
