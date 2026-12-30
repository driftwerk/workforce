//! What the person muted (DW-1303): a session, or a project (a folder and
//! its worktrees, with every session and branch to come in it), for an
//! hour, until tomorrow or until they turn it back on. A muted session
//! tells them nothing by pop-up, sound, voice or phone, and its boss
//! may ask them of it still: that is held until the mute is over; its row
//! still says what it waits on.
//!
//! Each mute is one of the person's settings (`mute.session.<id>`,
//! `mute.project.<folder>`). One that is over stays there, over, so what
//! was held back while it held isn't said all at once when it ends
//! ([`Mutes::hushed`]).

use std::collections::HashMap;

use chrono::{DateTime, Duration, NaiveTime, Utc};
use chrono_tz::Tz;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::needs_you::{at_local, MORNING};

/// What a hub that keeps mutes says it has.
pub const FEATURE: &str = "desk.mutes";
/// The setting whose change says the mutes moved.
pub const CHANGED: &str = "mute";
/// How every mute's setting begins.
pub const PREFIX: &str = "mute.";
const SESSION: &str = "mute.session.";
const PROJECT: &str = "mute.project.";
/// The longest mute named in minutes: a year.
const MOST_MINUTES: i64 = 366 * 24 * 60;
/// Before this hour a night is still the day before's: "tomorrow" is the
/// morning it ends in.
const NIGHT_ENDS: NaiveTime = match NaiveTime::from_hms_opt(4, 0, 0) {
    Some(t) => t,
    None => NaiveTime::MIN,
};

/// How long a mute is for, or that it is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MuteFor {
    Hour,
    /// Until 08:30 the next day, the person's time; chosen before 04:00,
    /// 08:30 the same day.
    Tomorrow,
    /// Until they turn it back on.
    Always,
    Minutes(i64),
    /// Not muted any more.
    Off,
}

impl MuteFor {
    /// When a mute made at `now` ends, in the person's `tz`; none for one
    /// that lasts until they turn it back on.
    fn until(self, now: DateTime<Utc>, tz: &Tz) -> Result<Option<DateTime<Utc>>, String> {
        match self {
            Self::Hour => Ok(Some(now + Duration::hours(1))),
            Self::Tomorrow => Ok(Some(tomorrow(now, tz))),
            Self::Always | Self::Off => Ok(None),
            Self::Minutes(m) if (1..=MOST_MINUTES).contains(&m) => {
                Ok(Some(now + Duration::minutes(m)))
            }
            Self::Minutes(_) => Err("A mute is for between a minute and a year.".into()),
        }
    }
}

/// When a mute "until tomorrow" chosen at `now` ends, in the person's `tz`:
/// the next day's morning, or this one's while it is still night.
fn tomorrow(now: DateTime<Utc>, tz: &Tz) -> DateTime<Utc> {
    let local = now.with_timezone(tz);
    let day = match local.time() < NIGHT_ENDS {
        true => local.date_naive(),
        false => local.date_naive() + Duration::days(1),
    };
    at_local(tz, day, MORNING)
}

/// What a mute is of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MuteOf {
    Session(Uuid),
    /// The project session's folder belongs to.
    ProjectOf(Uuid),
    /// A project, by a folder of it.
    Project(String),
}

/// Whether a session's own mute holds it, or its project's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MutedBy {
    Session,
    Project,
}

/// That a session is muted now, as its row says it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Muted {
    /// When it ends by itself; none, when the person turns it back on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<DateTime<Utc>>,
    pub by: MutedBy,
}

impl Muted {
    /// "until 14:05", "until Wed 30 Dec 08:30", "until they turn it back
    /// on", in the person's `tz`.
    pub fn until_words(&self, now: DateTime<Utc>, tz: &Tz) -> String {
        until_words(self.until, now, tz)
    }
}

/// [`Muted::until_words`] of a mute that ends at `until`.
pub fn until_words(until: Option<DateTime<Utc>>, now: DateTime<Utc>, tz: &Tz) -> String {
    let Some(until) = until.map(|u| u.with_timezone(tz)) else {
        return "until they turn it back on".into();
    };
    match until.date_naive() == now.with_timezone(tz).date_naive() {
        true => format!("until {}", until.format("%H:%M")),
        false => format!("until {}", until.format("%a %-d %b %H:%M")),
    }
}

/// A muted session, as the list of mutes gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MutedSession {
    pub id: Uuid,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<DateTime<Utc>>,
}

/// A muted project, as the list of mutes gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MutedProject {
    pub project: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<DateTime<Utc>>,
}

/// Everything muted now: sessions by a mute of their own, and projects.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MutesNow {
    pub sessions: Vec<MutedSession>,
    pub projects: Vec<MutedProject>,
}

/// One mute as it is kept: on since `from`, until `until` or until it is
/// turned off; or off since `at`, when what it was on since is `from`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    on: bool,
    from: DateTime<Utc>,
    /// When the person last set it.
    at: DateTime<Utc>,
    until: Option<DateTime<Utc>>,
}

impl Kept {
    /// Whether it held at `t`.
    fn held(&self, t: DateTime<Utc>) -> bool {
        let end = match self.on {
            true => self.until,
            false => Some(self.at),
        };
        self.from <= t && end.is_none_or(|end| t < end)
    }
}

/// The person's mutes, as this hub keeps them.
#[derive(Debug, Default)]
pub struct Mutes {
    sessions: HashMap<Uuid, Kept>,
    projects: HashMap<String, Kept>,
    /// The project of each folder asked of while a project is muted, read
    /// once.
    folders: Mutex<HashMap<String, String>>,
}

/// The key of a mute, and what it is kept as.
pub(crate) type Change = (String, Value);

impl Mutes {
    /// The mutes in the person's settings `rows`.
    pub(crate) fn from_settings(rows: Vec<(String, Value)>) -> Self {
        let mut mutes = Self::default();
        for (key, value) in rows {
            if let Err(e) = mutes.take(&key, value) {
                tracing::warn!(key, error = %e, "a mute couldn't be read: it doesn't hold");
            }
        }
        mutes
    }

    /// Takes the setting `key` as it now is.
    pub(crate) fn take(&mut self, key: &str, value: Value) -> eyre::Result<()> {
        let kept: Kept = serde_json::from_value(value)?;
        if let Some(id) = key.strip_prefix(SESSION) {
            self.sessions.insert(id.parse()?, kept);
        } else if let Some(project) = key.strip_prefix(PROJECT) {
            self.projects.insert(project.to_string(), kept);
        }
        Ok(())
    }

    /// The project's mute over the session `id` in `cwd`, unless the
    /// person set the session's own since they set the project's.
    fn over(&self, id: Uuid, cwd: &str) -> Option<Kept> {
        if self.projects.is_empty() {
            return None;
        }
        let project = self
            .folders
            .lock()
            .entry(cwd.to_string())
            .or_insert_with(|| project_key(cwd))
            .clone();
        self.projects
            .get(&project)
            .filter(|p| {
                self.sessions
                    .get(&id)
                    .is_none_or(|own| own.on || own.at < p.at)
            })
            .copied()
    }

    /// Whether the session `id` in `cwd` is muted at `now`, by the mute
    /// that holds it longest.
    pub fn of(&self, id: Uuid, cwd: &str, now: DateTime<Utc>) -> Option<Muted> {
        let muted = |k: Option<Kept>, by| {
            k.filter(|k| k.on && k.held(now))
                .map(|k| Muted { until: k.until, by })
        };
        let own = muted(self.sessions.get(&id).copied(), MutedBy::Session);
        let project = muted(self.over(id, cwd), MutedBy::Project);
        match (own, project) {
            (Some(own), Some(project)) => Some(
                match own
                    .until
                    .is_some_and(|o| project.until.is_none_or(|p| p > o))
                {
                    true => project,
                    false => own,
                },
            ),
            (own, project) => own.or(project),
        }
    }

    /// Whether what came of the session `id` in `cwd` at `t` was held back
    /// by a mute, one that is over since or not.
    pub fn hushed(&self, id: Uuid, cwd: &str, t: DateTime<Utc>) -> bool {
        self.sessions.get(&id).is_some_and(|k| k.held(t))
            || self.over(id, cwd).is_some_and(|k| k.held(t))
    }

    /// Everything muted at `now`, each session named by `name`; one it
    /// doesn't know is left out.
    pub fn now(&self, now: DateTime<Utc>, name: impl Fn(Uuid) -> Option<String>) -> MutesNow {
        let live = |k: &Kept| k.on && k.held(now);
        let mut sessions: Vec<MutedSession> = self
            .sessions
            .iter()
            .filter(|(_, k)| live(k))
            .filter_map(|(id, k)| {
                name(*id).map(|name| MutedSession {
                    id: *id,
                    name,
                    until: k.until,
                })
            })
            .collect();
        sessions.sort_by(|a, b| (&a.name, a.id).cmp(&(&b.name, b.id)));
        let mut projects: Vec<MutedProject> = self
            .projects
            .iter()
            .filter(|(_, k)| live(k))
            .map(|(project, k)| MutedProject {
                project: project.clone(),
                until: k.until,
            })
            .collect();
        projects.sort_by(|a, b| a.project.cmp(&b.project));
        MutesNow { sessions, projects }
    }

    /// The setting that mutes session `id`, in `cwd`, for `how` from `now`.
    /// Off, it says so over its project's mute too.
    pub(crate) fn session(
        &self,
        id: Uuid,
        cwd: &str,
        how: MuteFor,
        now: DateTime<Utc>,
        tz: &Tz,
    ) -> Result<Change, String> {
        let held = [self.sessions.get(&id).copied(), self.over(id, cwd)]
            .into_iter()
            .flatten()
            .filter(|k| k.held(now))
            .map(|k| k.from)
            .min();
        Ok((format!("{SESSION}{id}"), kept(held, how, now, tz)?))
    }

    /// The setting that mutes `project` for `how` from `now`.
    pub(crate) fn project(
        &self,
        project: &str,
        how: MuteFor,
        now: DateTime<Utc>,
        tz: &Tz,
    ) -> Result<Change, String> {
        let held = self
            .projects
            .get(project)
            .filter(|k| k.held(now))
            .map(|k| k.from);
        Ok((format!("{PROJECT}{project}"), kept(held, how, now, tz)?))
    }
}

/// A mute as it is kept once set to `how` at `now`, on since `held` when it
/// was on already.
fn kept(
    held: Option<DateTime<Utc>>,
    how: MuteFor,
    now: DateTime<Utc>,
    tz: &Tz,
) -> Result<Value, String> {
    let kept = Kept {
        on: how != MuteFor::Off,
        from: held.unwrap_or(now),
        at: now,
        until: how.until(now, tz)?,
    };
    serde_json::to_value(kept).map_err(|e| e.to_string())
}

/// The project a folder belongs to, as a mute names it: one name however
/// the folder is reached (through a link, or as a worktree of it).
pub(crate) fn project_key(cwd: &str) -> String {
    let project = crate::worktree::git_project(cwd);
    let project = match project.trim_end_matches('/') {
        "" => project.as_str(),
        trimmed => trimmed,
    };
    std::fs::canonicalize(project)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| project.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn set(m: &mut Mutes, change: Result<Change, String>) {
        let (key, value) = change.unwrap();
        m.take(&key, value).unwrap();
    }

    const TZ: Tz = chrono_tz::Europe::Berlin;
    const NOW: &str = "2026-03-02T10:00:00Z";

    #[test]
    fn a_session_is_muted_for_an_hour_until_tomorrow_or_until_turned_back_on() {
        let (id, now) = (Uuid::new_v4(), at(NOW));
        let mut m = Mutes::default();
        let until = |m: &Mutes, t| m.of(id, "/w/a", t).map(|m| m.until);
        assert_eq!(until(&m, now), None);

        set(&mut m, m_session(&Mutes::default(), id, MuteFor::Hour, now));
        assert_eq!(until(&m, now), Some(Some(at("2026-03-02T11:00:00Z"))));
        assert_eq!(
            until(&m, at("2026-03-02T11:00:00Z")),
            None,
            "it ends by itself"
        );

        let change = m_session(&m, id, MuteFor::Tomorrow, now);
        set(&mut m, change);
        assert_eq!(
            until(&m, now),
            Some(Some(at("2026-03-03T07:30:00Z"))),
            "the person's own morning"
        );

        let change = m_session(&m, id, MuteFor::Always, now);
        set(&mut m, change);
        assert_eq!(until(&m, at("2027-03-02T10:00:00Z")), Some(None));

        let change = m_session(&m, id, MuteFor::Off, now);
        set(&mut m, change);
        assert_eq!(until(&m, now), None);
    }

    #[test]
    fn until_tomorrow_is_the_next_morning_but_the_same_one_before_four() {
        // Berlin is an hour ahead of UTC on these days.
        for (chosen, ends) in [
            ("2026-03-01T23:30:00Z", "2026-03-02T07:30:00Z"), // 00:30
            ("2026-03-02T02:59:00Z", "2026-03-02T07:30:00Z"), // 03:59
            ("2026-03-02T03:00:00Z", "2026-03-03T07:30:00Z"), // 04:00
            ("2026-03-02T06:00:00Z", "2026-03-03T07:30:00Z"), // 07:00
            ("2026-03-02T10:00:00Z", "2026-03-03T07:30:00Z"), // 11:00
            ("2026-03-02T22:00:00Z", "2026-03-03T07:30:00Z"), // 23:00
        ] {
            assert_eq!(
                MuteFor::Tomorrow.until(at(chosen), &TZ),
                Ok(Some(at(ends))),
                "chosen at {chosen}"
            );
        }
    }

    fn m_session(m: &Mutes, id: Uuid, how: MuteFor, now: DateTime<Utc>) -> Result<Change, String> {
        m.session(id, "/w/a", how, now, &TZ)
    }

    #[test]
    fn a_session_turned_on_in_a_muted_project_stays_on_until_the_project_is_muted_again() {
        let (id, other, now) = (Uuid::new_v4(), Uuid::new_v4(), at(NOW));
        let later = |m| now + Duration::minutes(m);
        let mut m = Mutes::default();
        let change = m.project("/w/a", MuteFor::Always, now, &TZ);
        set(&mut m, change);
        let by = |m: &Mutes, id, cwd: &str, t| m.of(id, cwd, t).map(|m| m.by);
        assert_eq!(by(&m, id, "/w/a", now), Some(MutedBy::Project));
        assert_eq!(
            by(&m, other, "/w/a/.worktrees/new-branch", now),
            Some(MutedBy::Project),
            "its worktrees too"
        );
        assert_eq!(by(&m, other, "/w/b", now), None);

        let change = m_session(&m, id, MuteFor::Off, later(1));
        set(&mut m, change);
        assert_eq!(by(&m, id, "/w/a", later(1)), None);
        assert_eq!(by(&m, other, "/w/a", later(1)), Some(MutedBy::Project));

        let change = m.project("/w/a", MuteFor::Hour, later(2), &TZ);
        set(&mut m, change);
        assert_eq!(by(&m, id, "/w/a", later(2)), Some(MutedBy::Project));
    }

    #[test]
    fn the_mute_that_lasts_longest_is_the_one_said() {
        let (id, now) = (Uuid::new_v4(), at(NOW));
        let mut m = Mutes::default();
        let change = m_session(&m, id, MuteFor::Hour, now);
        set(&mut m, change);
        let change = m.project("/w/a", MuteFor::Always, now, &TZ);
        set(&mut m, change);
        let muted = m.of(id, "/w/a", now).unwrap();
        assert_eq!((muted.by, muted.until), (MutedBy::Project, None));
        let change = m_session(&m, id, MuteFor::Always, now);
        set(&mut m, change);
        assert_eq!(m.of(id, "/w/a", now).unwrap().by, MutedBy::Session);
    }

    #[test]
    fn what_a_mute_held_back_is_known_once_it_is_over() {
        let (id, now) = (Uuid::new_v4(), at(NOW));
        let later = |m| now + Duration::minutes(m);
        let mut m = Mutes::default();
        let change = m_session(&m, id, MuteFor::Hour, now);
        set(&mut m, change);
        // Made longer: still one mute, from when it began.
        let change = m_session(&m, id, MuteFor::Always, later(10));
        set(&mut m, change);
        assert!(m.hushed(id, "/w/a", later(5)));
        let change = m_session(&m, id, MuteFor::Off, later(20));
        set(&mut m, change);
        assert!(!m.hushed(id, "/w/a", now - Duration::minutes(1)));
        assert!(m.hushed(id, "/w/a", later(5)));
        assert!(!m.hushed(id, "/w/a", later(20)), "said again from then on");

        // Turned on out of its project's mute: what that held back too.
        let other = Uuid::new_v4();
        let change = m.project("/w/a", MuteFor::Always, now, &TZ);
        set(&mut m, change);
        let change = m_session(&m, other, MuteFor::Off, later(30));
        set(&mut m, change);
        assert!(m.hushed(other, "/w/a", later(5)));
        assert!(!m.hushed(other, "/w/a", later(31)));
    }

    #[test]
    fn a_mute_says_when_it_ends_in_the_persons_time() {
        let now = at(NOW);
        let words = |until: Option<&str>| until_words(until.map(at), now, &TZ);
        assert_eq!(words(None), "until they turn it back on");
        assert_eq!(words(Some("2026-03-02T11:00:00Z")), "until 12:00");
        assert_eq!(words(Some("2026-03-03T07:30:00Z")), "until Tue 3 Mar 08:30");
        assert!(MuteFor::Minutes(0).until(now, &TZ).is_err());
        assert!(MuteFor::Minutes(i64::MAX).until(now, &TZ).is_err());
    }

    #[test]
    fn a_mute_that_cant_be_read_doesnt_hold_and_the_rest_do() {
        let id = Uuid::new_v4();
        let (key, value) = m_session(&Mutes::default(), id, MuteFor::Always, at(NOW)).unwrap();
        let m = Mutes::from_settings(vec![
            ("mute.session.not-an-id".into(), value.clone()),
            ("mute.project./w/b".into(), serde_json::json!("yes")),
            (key, value),
        ]);
        assert!(m.of(id, "/w/b", at(NOW)).is_some());
        assert!(m.of(Uuid::new_v4(), "/w/b", at(NOW)).is_none());
    }
}
