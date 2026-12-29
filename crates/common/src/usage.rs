//! Plan usage as the plans' own clients report it: how full each window of
//! a Claude or ChatGPT plan is, and when it resets.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanKind {
    Claude,
    Chatgpt,
}

impl PlanKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Chatgpt => "chatgpt",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "claude" => Some(Self::Claude),
            "chatgpt" => Some(Self::Chatgpt),
            _ => None,
        }
    }
}

/// One window of a plan: how much of it is used, 0 to 100, and when it
/// starts over.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Window {
    pub used_percent: f64,
    pub resets_at: Option<DateTime<Utc>>,
    pub minutes: u32,
}

impl Window {
    /// The window as it stands at `now`: once its reset has passed it has
    /// begun again, nothing known used in it until it is read again. Its
    /// reset is kept, so a reader can tell it reset since it was read.
    pub fn as_of(&self, now: DateTime<Utc>) -> Window {
        match self.resets_at.is_some_and(|r| r <= now) {
            true => Window {
                used_percent: 0.0,
                ..self.clone()
            },
            false => self.clone(),
        }
    }
}

/// `windows` as they stand at `now` ([`Window::as_of`]).
pub fn as_of(windows: &[Window], now: DateTime<Utc>) -> Vec<Window> {
    windows.iter().map(|w| w.as_of(now)).collect()
}

/// A plan's windows as read at `at`, kept under `key`: a login, or the
/// plan's account.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanReading {
    pub key: String,
    pub plan: PlanKind,
    pub windows: Vec<Window>,
    pub at: DateTime<Utc>,
}

/// Claude's five-hour window, in minutes.
pub const FIVE_HOUR: u32 = 300;
/// Claude's weekly window, in minutes.
pub const SEVEN_DAY: u32 = 10_080;

/// How long nothing may be heard of a full or nearly full login before its
/// plan is read again: a provider may start its windows over early.
pub const READ_EVERY: chrono::TimeDelta = chrono::TimeDelta::minutes(15);
/// How long a login with room goes unread: what is used of its plan
/// elsewhere (another terminal, another computer) shows within it.
pub const IDLE_READ_EVERY: chrono::TimeDelta = chrono::TimeDelta::minutes(30);
/// How long after a reset a login is read: the provider has begun its
/// window again by then.
pub const RESET_GRACE: chrono::TimeDelta = chrono::TimeDelta::minutes(1);
/// The longest a login whose reads keep failing waits for the next.
pub const READ_BACKOFF_MAX: chrono::TimeDelta = chrono::TimeDelta::hours(4);
/// How far into a plan window, in percent, a login is nearly full: the
/// plan-usage guard's threshold, past which a move takes it last.
pub const NEARLY_FULL: f64 = 80.0;

/// When a login was last heard of: anything at all (a reading, a call on
/// it that served), and a reading of its plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heard {
    pub any: Option<DateTime<Utc>>,
    pub read: Option<DateTime<Utc>>,
}

impl Heard {
    /// Heard of only by a reading of its plan at `at`.
    pub fn reading(at: Option<DateTime<Utc>>) -> Self {
        Self { any: at, read: at }
    }
}

/// Why a login's plan is read now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadDue {
    /// Nothing was ever heard of it, or its plan never read.
    Never,
    /// A window at 100%, or a stop, holds it, with nothing heard for
    /// [`READ_EVERY`]: a provider turns its read away.
    Full,
    /// A nearly full window with nothing heard for [`READ_EVERY`], or a
    /// reset of a nearly full window or a stop passed [`RESET_GRACE`] ago
    /// with nothing heard since.
    Limit,
    /// Its plan unread for [`IDLE_READ_EVERY`].
    Idle,
}

/// How many logins' plans are read at once: Desk's probe processes and
/// the hub's ChatGPT reads alike.
pub const READS_AT_ONCE: usize = 4;

/// Why a login's plan is read at `now`, if it is, as `heard` says, its plan
/// as last read `windows`, a stop on it lasting until `stopped`.
pub fn read_due(
    heard: Heard,
    windows: &[Window],
    stopped: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<ReadDue> {
    let (Some(any), Some(read)) = (heard.any, heard.read) else {
        return Some(ReadDue::Never);
    };
    let at_least = |used: f64| {
        windows
            .iter()
            .filter(move |w| w.minutes <= SEVEN_DAY && w.used_percent >= used)
    };
    let holds = |used: f64| at_least(used).any(|w| w.resets_at.is_none_or(|r| r > now));
    let stops = stopped.is_some_and(|s| s > now);
    let unheard = now - any >= READ_EVERY;
    let reset_since = at_least(NEARLY_FULL)
        .filter_map(|w| w.resets_at)
        .chain(stopped)
        .any(|reset| reset > any && reset + RESET_GRACE <= now);
    ((holds(100.0) || stops) && unheard)
        .then_some(ReadDue::Full)
        .or_else(|| ((holds(NEARLY_FULL) && unheard) || reset_since).then_some(ReadDue::Limit))
        .or_else(|| (now - read >= IDLE_READ_EVERY).then_some(ReadDue::Idle))
}

/// How long a login waits for its next read once `failures` reads of it in
/// a row failed: [`READ_EVERY`], doubled for each failure after the first,
/// at most [`READ_BACKOFF_MAX`].
pub fn read_backoff(failures: u32) -> chrono::TimeDelta {
    READ_EVERY
        .checked_mul(1 << failures.saturating_sub(1).min(8))
        .map_or(READ_BACKOFF_MAX, |wait| wait.min(READ_BACKOFF_MAX))
}

/// How long a Claude window is, by the name Claude Code gives it; Claude
/// sends no lengths.
pub fn claude_window(kind: &str) -> Option<u32> {
    match kind {
        "five_hour" => Some(FIVE_HOUR),
        "seven_day" => Some(SEVEN_DAY),
        _ => None,
    }
}

/// What a limit window stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// The plan: every session on the account.
    Plan,
    /// One model's own weekly window (`opus`, `sonnet`): that model only.
    Model(&'static str),
    /// Extra usage, monthly credits or a spend cap: pay-as-you-go used up,
    /// which stops no plan session.
    Credit,
}

/// Windows that are pay-as-you-go, not the plan's: a closed list, so a name
/// not known here fails closed as the plan's.
const CREDIT_WINDOWS: &[&str] = &["overage", "extra_usage", "monthly", "spend_limit"];

/// The models that have a weekly window of their own.
const MODEL_WINDOWS: &[&str] = &["opus", "sonnet"];

/// What the window a provider names stops. `five_hour`, `seven_day`, Codex's
/// `primary`/`secondary`, an unnamed window and any name not known here are
/// the plan's. Shared by the hub and Desk.
pub fn window_reach(name: Option<&str>) -> Reach {
    let Some(name) = name else {
        return Reach::Plan;
    };
    if CREDIT_WINDOWS.contains(&name) {
        return Reach::Credit;
    }
    match name.strip_prefix("seven_day_") {
        Some(model) => MODEL_WINDOWS
            .iter()
            .find(|m| **m == model)
            .map_or(Reach::Plan, |m| Reach::Model(m)),
        None => Reach::Plan,
    }
}

/// Whether a limit window, by name, stops the whole plan.
pub fn window_stops_plan(name: Option<&str>) -> bool {
    window_reach(name) == Reach::Plan
}

/// The non-plan window a Claude Code limit notice names, read only from the
/// notice's own opening (a line that starts "You're out of extra usage",
/// "You're out of usage credits", "You've hit your Opus limit"): a plan
/// limit that merely mentions extra usage ("… /extra-usage to keep going")
/// or a model anywhere in its text is the plan's.
pub fn claude_notice_window(text: &str) -> Option<&'static str> {
    let normal = text.replace(['\u{2018}', '\u{2019}'], "'").to_lowercase();
    normal.lines().find_map(|line| {
        let line = line
            .trim()
            .trim_start_matches('…')
            .trim_start_matches("> ")
            .trim_start();
        let line = line
            .strip_prefix("api error:")
            .map_or(line, str::trim_start);
        if line.starts_with("you're out of extra usage")
            || line.starts_with("you're out of usage credits")
        {
            return Some("overage");
        }
        let rest = line
            .strip_prefix("you've hit your ")
            .or_else(|| line.strip_prefix("you've reached your "))?;
        MODEL_WINDOWS.iter().find_map(|m| {
            let tail = rest.strip_prefix(m)?;
            let tail = tail.trim_start();
            (tail.starts_with("limit") || tail.starts_with("weekly limit")).then_some(match *m {
                "opus" => "seven_day_opus",
                _ => "seven_day_sonnet",
            })
        })
    })
}

/// How Claude Code opens a notice that the provider refused the account
/// itself, lower-cased: the organisation turned Claude Code off (an unpaid
/// bill, an admin's switch), the account is on hold, suspended or disabled.
/// Unlike a limit it does not lift at a reset, and unlike a revoked token it
/// can lift without a new sign-in, once the account is put right. The shared
/// rule of the hub's own calls and Desk's sessions.
const ACCOUNT_REFUSAL_OPENINGS: &[&str] = &[
    "your organization has disabled claude subscription access",
    "your organisation has disabled claude subscription access",
    "your account is on hold",
    "your account has been disabled",
    "your account has been suspended",
    "your organization has been disabled",
    "your organization has been suspended",
    "your organisation has been disabled",
    "your organisation has been suspended",
    "your organization is not authorized",
    "your organization isn't authorized",
    "your organization does not have access to claude code",
    "your account is not authorized for claude code",
    "your account isn't authorized for claude code",
    "your organization's billing",
    "your account has a billing issue",
];

/// A line as Claude Code's notice starts it, lower-cased: trimmed, past any
/// blockquote marker or ellipsis a caller quoted it behind, and past the
/// generic "API Error:" prefix.
fn notice_line(line: &str) -> &str {
    let line = line
        .trim()
        .trim_start_matches('…')
        .trim_start_matches("> ")
        .trim_start_matches('…')
        .trim_start();
    line.strip_prefix("api error:")
        .map_or(line, str::trim_start)
}

/// Why the provider refused the account itself, in plain words, when
/// `text` carries that refusal where Claude Code puts one (at the start of
/// a line: narration that quotes one is not one). None for anything else.
pub fn claude_account_refusal(text: &str) -> Option<&'static str> {
    let normal = text.replace(['\u{2018}', '\u{2019}'], "'").to_lowercase();
    normal
        .lines()
        .map(notice_line)
        .any(|line| ACCOUNT_REFUSAL_OPENINGS.iter().any(|o| line.starts_with(o)))
        .then(|| claude_refusal_reason(text))
}

/// What an account refusal says, in plain words for the person: why the
/// login was turned away.
pub fn claude_refusal_reason(text: &str) -> &'static str {
    let lower = text.replace(['\u{2018}', '\u{2019}'], "'").to_lowercase();
    if lower.contains("disabled claude subscription access") {
        "its organisation has turned off Claude Code access"
    } else if lower.contains("on hold") {
        "the account is on hold"
    } else if lower.contains("suspended") {
        "the account is suspended"
    } else if lower.contains("billing") {
        "the account has a billing problem"
    } else if lower.contains("authorized") || lower.contains("does not have access") {
        "the account isn't allowed to use Claude Code"
    } else {
        "the account is disabled"
    }
}

/// `windows`, shortest first.
pub fn ordered(mut windows: Vec<Window>) -> Vec<Window> {
    windows.sort_by_key(|w| w.minutes);
    windows
}

/// A percentage to a tenth, as the plans' clients show it.
pub fn percent(used: f64) -> f64 {
    (used * 10.0).round() / 10.0
}

/// The windows Desk's plugin read from a Claude Code session:
/// `rateLimits` of `{kind, percentUsed, resetsAt}`, the reset an ISO 8601
/// time. A window of a kind with no known length is left out.
pub fn claude_mod_usage(limits: &Value) -> Vec<Window> {
    let windows = limits
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| {
            Some(Window {
                used_percent: percent(l.get("percentUsed")?.as_f64()?),
                resets_at: l
                    .get("resetsAt")
                    .and_then(Value::as_str)
                    .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                    .map(|at| at.to_utc()),
                minutes: claude_window(l.get("kind")?.as_str()?)?,
            })
        })
        .collect();
    ordered(windows)
}

/// The `rateLimits` a Claude Code `rate_limit_event` says, in the shape
/// Desk's plugin reports them ([`claude_mod_usage`]): `unifiedWindows` by
/// name, each `{utilization, resetsAt}`, the utilisation a fraction, the
/// reset epoch seconds. `None` for any other event, or one with no windows.
pub fn claude_event_limits(event: &Value) -> Option<Value> {
    if event.get("type").and_then(Value::as_str) != Some("rate_limit_event") {
        return None;
    }
    let limits: Vec<Value> = event
        .pointer("/rate_limit_info/unifiedWindows")?
        .as_object()?
        .iter()
        .filter_map(|(kind, w)| {
            Some(serde_json::json!({
                "kind": kind,
                "percentUsed": w.get("utilization")?.as_f64()? * 100.0,
                "resetsAt": w
                    .get("resetsAt")
                    .and_then(Value::as_i64)
                    .and_then(|at| DateTime::from_timestamp(at, 0))
                    .map(|at| at.to_rfc3339()),
            }))
        })
        .collect();
    (!limits.is_empty()).then_some(Value::Array(limits))
}

/// The windows of a Codex rate-limit snapshot: `rateLimits.primary` and
/// `.secondary`, each `{usedPercent, windowDurationMins, resetsAt}`, the
/// reset in epoch seconds. A window without a length is left out.
pub fn codex_usage(snapshot: &Value) -> Vec<Window> {
    let windows = ["primary", "secondary"]
        .into_iter()
        .filter_map(|name| {
            let w = snapshot.pointer(&format!("/rateLimits/{name}"))?;
            Some(Window {
                used_percent: percent(w.get("usedPercent")?.as_f64()?),
                resets_at: w
                    .get("resetsAt")
                    .and_then(Value::as_i64)
                    .and_then(|at| DateTime::from_timestamp(at, 0)),
                minutes: u32::try_from(w.get("windowDurationMins")?.as_i64()?).ok()?,
            })
        })
        .collect();
    ordered(windows)
}

/// The key a plan's account is known by across hubs: a hash of its ids, so
/// the ids themselves never leave the hub. `None` without any.
pub fn account_key(kind: PlanKind, ids: &[String]) -> Option<String> {
    let ids: Vec<&str> = ids
        .iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty())
        .collect();
    if ids.is_empty() {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(kind.as_str());
    ids.iter().for_each(|id| {
        hash.update([0]);
        hash.update(id);
    });
    Some(hex::encode(&hash.finalize()[..8]))
}

/// Which login a reading is of: one in a hub's vault (keyed, and the person
/// it is per-user for), or this Mac's own sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginRef {
    Hub {
        login: String,
        owner: Option<String>,
    },
    Mac,
}

impl LoginRef {
    /// The person the login is per-user for; none for a shared login or
    /// this Mac's.
    pub fn owner(&self) -> Option<&str> {
        match self {
            Self::Hub { owner, .. } => owner.as_deref(),
            Self::Mac => None,
        }
    }
}

/// How full a plan's windows were when it was last used.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub kind: PlanKind,
    pub login: LoginRef,
    pub account: Option<String>,
    pub plan: Option<String>,
    pub windows: Vec<Window>,
    pub observed_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn at(rfc3339: &str) -> Option<DateTime<Utc>> {
        Some(DateTime::parse_from_rfc3339(rfc3339).unwrap().to_utc())
    }

    #[test]
    fn a_refusal_of_the_account_itself_is_told_from_any_other_line_and_said_plainly() {
        let org = "Your organization has disabled Claude subscription access for Claude Code · Use an Anthropic API key instead";
        assert_eq!(
            claude_account_refusal(org),
            Some("its organisation has turned off Claude Code access")
        );
        assert_eq!(
            claude_account_refusal("> … Your account is on hold. Contact support."),
            Some("the account is on hold")
        );
        assert!(claude_account_refusal("You’ve hit your weekly limit · resets 4pm").is_none());
        // Said mid-answer, it isn't Claude Code's notice.
        assert!(claude_account_refusal("I read that your account is on hold upstream.").is_none());
    }

    #[test]
    fn a_login_is_read_on_a_steady_cadence_and_sooner_when_nearly_full_or_past_a_reset() {
        let now = DateTime::parse_from_rfc3339("2026-12-22T12:00:00Z")
            .unwrap()
            .to_utc();
        let mins = chrono::TimeDelta::minutes;
        let w = |used: f64, resets: Option<DateTime<Utc>>| Window {
            used_percent: used,
            resets_at: resets,
            minutes: FIVE_HOUR,
        };
        let due = |at: Option<DateTime<Utc>>, windows: &[Window], stopped| {
            read_due(Heard::reading(at), windows, stopped, now)
        };
        let (never, idle, limit, full) = (
            Some(ReadDue::Never),
            Some(ReadDue::Idle),
            Some(ReadDue::Limit),
            Some(ReadDue::Full),
        );
        let later = Some(now + mins(60));
        assert_eq!(due(None, &[], None), never, "nothing ever heard");
        let served = |any, read| Heard { any, read };
        assert_eq!(
            read_due(served(Some(now - mins(1)), None), &[], None, now),
            never,
            "heard of, never read"
        );
        let stale = Some(now - READ_EVERY);
        assert_eq!(
            due(stale, &[w(40.0, later)], None),
            None,
            "room, a quarter of an hour on"
        );
        assert_eq!(
            due(
                Some(now - IDLE_READ_EVERY + mins(1)),
                &[w(40.0, later)],
                None
            ),
            None,
            "room, not yet half an hour on"
        );
        let unread = Some(now - IDLE_READ_EVERY);
        assert_eq!(
            due(unread, &[w(40.0, later)], None),
            idle,
            "room, half an hour on"
        );
        assert_eq!(
            due(unread, &[], None),
            idle,
            "no windows said, half an hour on"
        );
        assert_eq!(
            read_due(
                served(Some(now - mins(1)), unread),
                &[w(40.0, later)],
                None,
                now
            ),
            idle,
            "a call served lately says nothing of its windows"
        );
        assert_eq!(due(stale, &[], None), None, "heard of, no windows said");
        assert_eq!(
            due(stale, &[w(85.0, later)], None),
            limit,
            "nearly full, a quarter of an hour on"
        );
        assert_eq!(
            due(unread, &[w(85.0, later)], None),
            limit,
            "nearly full and unread for half an hour: read for its limit"
        );
        assert_eq!(
            due(stale, &[w(100.0, None)], None),
            full,
            "full, no reset said"
        );
        assert_eq!(
            due(stale, &[w(100.0, later), w(10.0, None)], None),
            full,
            "full in one window, room in another"
        );
        assert_eq!(
            due(Some(now - mins(5)), &[w(100.0, later)], None),
            None,
            "full, heard lately"
        );
        assert_eq!(
            read_due(
                served(Some(now - mins(5)), stale),
                &[w(100.0, later)],
                None,
                now
            ),
            None,
            "full, a call served on it lately"
        );
        assert_eq!(due(stale, &[], later), full, "stopped");
        let heard = Some(now - mins(10));
        assert_eq!(
            due(heard, &[w(100.0, Some(now - mins(2)))], None),
            limit,
            "its window reset two minutes ago"
        );
        assert_eq!(
            due(
                heard,
                &[w(100.0, Some(now - chrono::TimeDelta::seconds(20)))],
                None
            ),
            None,
            "a moment for the provider first"
        );
        assert_eq!(
            due(heard, &[w(30.0, Some(now - mins(2)))], None),
            None,
            "a window with room reset: read on its cadence"
        );
        assert_eq!(
            due(Some(now - mins(5)), &[w(100.0, Some(now - mins(8)))], None),
            None,
            "heard since it reset"
        );
        assert_eq!(
            due(heard, &[], Some(now - mins(3))),
            limit,
            "the reset its stop said passed"
        );
    }

    #[test]
    fn a_window_past_its_reset_reads_as_begun_again() {
        let now = DateTime::parse_from_rfc3339("2026-12-22T12:00:00Z")
            .unwrap()
            .to_utc();
        let w = |used: f64, resets: Option<DateTime<Utc>>| Window {
            used_percent: used,
            resets_at: resets,
            minutes: FIVE_HOUR,
        };
        let passed = Some(now - chrono::TimeDelta::minutes(1));
        let ahead = Some(now + chrono::TimeDelta::minutes(1));
        assert_eq!(
            as_of(&[w(100.0, passed), w(70.0, ahead), w(40.0, None)], now),
            [w(0.0, passed), w(70.0, ahead), w(40.0, None)]
        );
        assert_eq!(
            w(90.0, Some(now)).as_of(now),
            w(0.0, Some(now)),
            "on the reset"
        );
    }

    #[test]
    fn a_login_whose_reads_fail_waits_twice_as_long_each_time_up_to_four_hours() {
        let waits: Vec<i64> = (1..=7).map(|n| read_backoff(n).num_minutes()).collect();
        assert_eq!(waits, [15, 30, 60, 120, 240, 240, 240]);
        assert_eq!(read_backoff(0), READ_EVERY);
        assert_eq!(read_backoff(u32::MAX), READ_BACKOFF_MAX);
    }

    #[test]
    fn a_rate_limit_events_windows_are_said_as_the_plugin_says_them() {
        let event = json!({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected",
        "unifiedWindows": {
            "five_hour": {"utilization": 1.0, "resetsAt": 1_790_676_600},
            "seven_day": {"utilization": 0.69},
            "seven_day_opus": {"utilization": 0.2, "resetsAt": 1_790_956_800},
            "broken": {"resetsAt": 1}
        }}});
        let limits = claude_event_limits(&event).unwrap();
        assert_eq!(
            claude_mod_usage(&limits),
            [
                Window {
                    used_percent: 100.0,
                    resets_at: DateTime::from_timestamp(1_790_676_600, 0),
                    minutes: FIVE_HOUR
                },
                Window {
                    used_percent: 69.0,
                    resets_at: None,
                    minutes: SEVEN_DAY
                },
            ],
            "a model's own window and one with no utilisation are left out"
        );
        assert_eq!(claude_event_limits(&json!({"type": "result"})), None);
        assert_eq!(
            claude_event_limits(
                &json!({"type": "rate_limit_event", "rate_limit_info": {"unifiedWindows": {}}})
            ),
            None
        );
    }

    #[test]
    fn a_claude_sessions_limits_are_its_windows() {
        let limits = json!([
            {"kind": "seven_day", "percentUsed": 38, "resetsAt": "2026-11-02T09:00:00Z"},
            {"kind": "five_hour", "percentUsed": 62.5, "resetsAt": "2026-10-29T19:10:00Z"},
            {"kind": "spend_limit", "percentUsed": 3}
        ]);
        assert_eq!(
            claude_mod_usage(&limits),
            [
                Window {
                    used_percent: 62.5,
                    resets_at: at("2026-10-29T19:10:00Z"),
                    minutes: FIVE_HOUR
                },
                Window {
                    used_percent: 38.0,
                    resets_at: at("2026-11-02T09:00:00Z"),
                    minutes: SEVEN_DAY
                },
            ]
        );
        assert_eq!(
            claude_mod_usage(&json!([{"kind": "five_hour", "percentUsed": 7}])),
            [Window {
                used_percent: 7.0,
                resets_at: None,
                minutes: FIVE_HOUR
            }],
            "a window without its reset"
        );
        assert!(claude_mod_usage(&json!(null)).is_empty());
    }

    #[test]
    fn only_the_plans_own_windows_stop_the_plan() {
        for plan in [None, Some("five_hour"), Some("seven_day"), Some("primary")] {
            assert!(window_stops_plan(plan), "{plan:?}");
        }
        for not in [
            "overage",
            "seven_day_opus",
            "seven_day_sonnet",
            "extra_usage",
            "monthly",
        ] {
            assert!(!window_stops_plan(Some(not)), "{not}");
        }
    }

    #[test]
    fn extra_usage_and_model_windows_are_not_the_plans_windows() {
        // The windows Claude Code reports, as the Desk plugin passes them.
        let limits = json!([
            {"kind": "five_hour", "percentUsed": 34, "resetsAt": "2026-11-11T13:39:00Z"},
            {"kind": "seven_day", "percentUsed": 41, "resetsAt": "2026-11-16T09:00:00Z"},
            {"kind": "seven_day_opus", "percentUsed": 100, "resetsAt": "2026-11-16T09:00:00Z"},
            {"kind": "extra_usage", "percentUsed": 100, "resetsAt": "2026-12-01T00:00:00Z"}
        ]);
        let windows = claude_mod_usage(&limits);
        assert_eq!(windows.len(), 2, "only the plan's own: {windows:?}");
        assert!(windows.iter().all(|w| w.used_percent < 100.0));
    }

    #[test]
    fn a_codex_snapshot_is_its_windows() {
        let snapshot = json!({"rateLimits": {
            "primary": {"usedPercent": 12, "windowDurationMins": 300, "resetsAt": 1793300000},
            "secondary": {"usedPercent": 40, "windowDurationMins": null, "resetsAt": 1793800000}}});
        assert_eq!(
            codex_usage(&snapshot),
            [Window {
                used_percent: 12.0,
                resets_at: DateTime::from_timestamp(1_793_300_000, 0),
                minutes: 300
            }],
            "a window without a length is left out"
        );
    }

    #[test]
    fn an_account_is_keyed_without_its_ids() {
        let ids = vec!["org-1".to_string(), "person@example.com".to_string()];
        let key = account_key(PlanKind::Claude, &ids).unwrap();
        assert_eq!(key.len(), 16);
        assert!(!key.contains("org-1"));
        assert_eq!(account_key(PlanKind::Claude, &ids), Some(key.clone()));
        assert_ne!(account_key(PlanKind::Chatgpt, &ids), Some(key));
        assert_eq!(account_key(PlanKind::Claude, &[" ".into()]), None);
    }
}
