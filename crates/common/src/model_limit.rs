//! A Claude login's limit on one model, and whether it may be charged as
//! extra usage: what Claude Code's reports and notices say of either.
//! Shared by the hub and Desk, so both read them by one rule.

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::usage::{notice_line, window_reach, Reach, READ_EVERY};

/// The families Claude's models come in: `fable`, `claude-fable-5-2` and
/// `fable[1m]` are one.
const FAMILIES: &[&str] = &["fable", "opus", "sonnet", "haiku"];

/// The weekly window of the models a plan includes only so much of. Its
/// name doesn't say which model it stopped: the notice, or the call, does.
pub const INCLUDED_WINDOW: &str = "seven_day_overage_included";

/// How long a model that asks for usage credits is held on a login, as such
/// a refusal names no reset: the longest any window lasts.
pub const CREDITS_HOLD: TimeDelta = TimeDelta::days(7);

/// The family `model` belongs to. `None` for a name that says none, such as
/// `default` or `opusplan`, which runs on more than one.
pub fn claude_family(model: &str) -> Option<&'static str> {
    let lower = model.to_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find_map(|word| FAMILIES.iter().find(|f| **f == word).copied())
}

/// `family` as a person reads it: "Fable".
pub fn family_name(family: &str) -> String {
    let mut letters = family.chars();
    letters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(letters).collect()
    })
}

/// What a stop on `window` reaches, by a call on `model` (or the model its
/// notice names): one model's only where both the window and the model are
/// known. Anything else is as [`window_reach`] says.
pub fn stop_reach(window: Option<&str>, model: Option<&str>) -> Reach {
    match (window, model.and_then(claude_family)) {
        (Some(INCLUDED_WINDOW), Some(family)) => Reach::Model(family),
        _ => window_reach(window),
    }
}

/// What a notice says of one model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelNotice {
    /// Its own limit was hit ("You've hit your Opus limit").
    Limit(&'static str),
    /// It needs usage credits on this login ("Fable 5 requires usage
    /// credits").
    Credits(&'static str),
}

impl ModelNotice {
    pub fn family(self) -> &'static str {
        match self {
            Self::Limit(family) | Self::Credits(family) => family,
        }
    }
}

/// The model a Claude Code notice says is stopped, read only where the CLI
/// opens one, at the start of a line.
pub fn claude_model_notice(text: &str) -> Option<ModelNotice> {
    let normal = text.replace(['\u{2018}', '\u{2019}'], "'").to_lowercase();
    normal.lines().map(notice_line).find_map(|line| {
        if let Some((name, _)) = line.split_once(" requires usage credits") {
            return named(name).map(ModelNotice::Credits);
        }
        let rest = line
            .strip_prefix("you've hit your ")
            .or_else(|| line.strip_prefix("you've reached your "))?;
        let (name, _) = rest.split_once(" limit")?;
        named(name.strip_suffix(" weekly").unwrap_or(name)).map(ModelNotice::Limit)
    })
}

/// The family `name` is, when it is a model's name and nothing more:
/// "fable", "claude opus 5.6", "fable 5 (1m context)".
fn named(name: &str) -> Option<&'static str> {
    let name = name.split(" (").next().unwrap_or(name);
    let mut words = name.split_whitespace().skip_while(|w| *w == "claude");
    let first = words.next()?;
    let family = FAMILIES.iter().find(|f| **f == first).copied()?;
    words
        .all(|w| w.chars().all(|c| c.is_ascii_digit() || c == '.'))
        .then_some(family)
}

/// A login held for one model: its other models are served as usual.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelHold {
    /// The model's family ([`claude_family`]).
    pub model: String,
    /// The window it stopped on; `None` where the model needs credits.
    #[serde(default)]
    pub window: Option<String>,
    pub until: DateTime<Utc>,
    /// Whether `until` is a reset the provider said, not one Desk or the
    /// hub picked: only a reset that was said is told as one.
    pub said: bool,
    /// When the refusal was heard.
    pub at: DateTime<Utc>,
    /// Since when a report shows room for the model again. Kept until the
    /// hold would have ended, so an older copy of it (another computer's)
    /// doesn't bring it back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over_at: Option<DateTime<Utc>>,
}

impl ModelHold {
    /// Until when no session is put on the login for it: its reset, or where
    /// none was said, the latest it could be. The hub's own calls may try the
    /// model again sooner, at `until`.
    pub fn bars_until(&self) -> DateTime<Utc> {
        match self.said {
            true => self.until,
            false => self.until.max(self.at + CREDITS_HOLD),
        }
    }

    /// Whether it keeps sessions from being put on the login at `now`.
    pub fn bars(&self, now: DateTime<Utc>) -> bool {
        self.over_at.is_none() && self.bars_until() > now
    }

    /// Whether it holds the model at `now`: no call asks for it.
    pub fn live(&self, now: DateTime<Utc>) -> bool {
        self.over_at.is_none() && self.until > now
    }
}

/// How near two copies of one hold may be, each by its own computer's
/// clock.
const SAME_HOLD: TimeDelta = TimeDelta::minutes(2);

/// Keeps `new` among `holds`, one for each model: the later refusal, unless
/// a report since showed room. Whether that is news.
pub fn keep_hold(holds: &mut Vec<ModelHold>, new: ModelHold, now: DateTime<Utc>) -> bool {
    holds.retain(|h| h.bars_until() > now);
    if new.bars_until() <= now {
        return false;
    }
    let Some(old) = holds.iter_mut().find(|h| h.model == new.model) else {
        holds.push(new);
        return true;
    };
    if old.over_at.is_some_and(|over| new.at <= over) {
        return false;
    }
    if new.over_at.is_some_and(|over| old.at <= over) {
        *old = new;
        return true;
    }
    let told_again = old.over_at.is_none()
        && (new.at - old.at).abs() < SAME_HOLD
        && (new.until - old.until).abs() < SAME_HOLD;
    if told_again || new.at <= old.at {
        return false;
    }
    // A later refusal that names no reset doesn't undo one that did.
    match old.live(now) && old.said && !new.said {
        true => old.at = new.at,
        false => *old = new,
    }
    true
}

/// Room a report showed for one model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRoom {
    pub model: &'static str,
    pub window: String,
    /// Whether the call that reported it ran on that model.
    pub own: bool,
}

/// Ends each of `holds` that `room`, reported by a call begun at `began`,
/// shows is over: heard before that call began, on the window that has room.
/// One on no window (the model needed credits) ends only by a call on that
/// model. Whether any did.
pub fn end_holds(holds: &mut [ModelHold], room: &[ModelRoom], began: DateTime<Utc>) -> bool {
    let mut ended = false;
    for hold in holds.iter_mut().filter(|h| h.over_at.is_none()) {
        let shown = room.iter().any(|r| {
            r.model == hold.model && hold.window.as_ref().map_or(r.own, |w| *w == r.window)
        });
        if shown && hold.at <= began {
            hold.over_at = Some(began);
            ended = true;
        }
    }
    ended
}

/// Whether a call past a login's own limits is charged as extra usage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExtraUsage {
    /// Refused, for a reason that lasts until someone changes it.
    Off,
    /// Allowed, or in use.
    On,
    /// Not said, or anything not known here.
    #[default]
    Unknown,
}

/// The reasons that keep extra usage off until someone changes a setting:
/// a closed list. Those that end by themselves (`org_level_disabled_until`,
/// `out_of_credits`, a spending cap) are left out, so they read as unknown.
const LASTING_REASONS: &[&str] = &[
    "org_level_disabled",
    "org_service_level_disabled",
    "seat_tier_level_disabled",
    "member_level_disabled",
];

/// [`ExtraUsage`] as a report said it at `at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtraUsageRead {
    pub state: ExtraUsage,
    pub at: DateTime<Utc>,
}

impl ExtraUsageRead {
    /// What it says at `now`: unknown once older than [`READ_EVERY`], or
    /// when its time can't be right.
    pub fn as_of(&self, now: DateTime<Utc>) -> ExtraUsage {
        match self.at <= now && now - self.at <= READ_EVERY {
            true => self.state,
            false => ExtraUsage::Unknown,
        }
    }
}

/// What a round's `rate_limit_event`s said, beyond how full the plan is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeReport {
    /// `None` when no report had a field for it: that says nothing, so it
    /// never renews, nor clears, what an earlier round's said.
    pub extra: Option<ExtraUsage>,
    /// The windows last reported with room, by name.
    open: Vec<String>,
}

impl ClaudeReport {
    /// Takes in `event`, if it is a report.
    pub fn hear(&mut self, event: &Value) {
        let Some(info) = report_of(event) else {
            return;
        };
        self.extra = extra_usage(info).or(self.extra);
        let Some(windows) = info.get("unifiedWindows").and_then(Value::as_object) else {
            return;
        };
        let refused = (info.get("status").and_then(Value::as_str) == Some("rejected"))
            .then(|| info.get("rateLimitType").and_then(Value::as_str))
            .flatten();
        self.open = windows
            .iter()
            .filter(|(name, w)| {
                refused != Some(name.as_str())
                    && w.get("utilization")
                        .and_then(Value::as_f64)
                        .is_some_and(|used| used < 1.0)
            })
            .map(|(name, _)| name.clone())
            .collect();
    }

    /// The models it showed room for, as said by a call on `model`.
    pub fn room(&self, model: Option<&str>) -> Vec<ModelRoom> {
        let called = model.and_then(claude_family);
        self.open
            .iter()
            .filter_map(|window| match stop_reach(Some(window.as_str()), model) {
                Reach::Model(model) => Some(ModelRoom {
                    model,
                    window: window.clone(),
                    own: called == Some(model),
                }),
                Reach::Plan | Reach::Credit => None,
            })
            .collect()
    }
}

/// What a `rate_limit_event` reports; `None` for any other event.
fn report_of(event: &Value) -> Option<&Value> {
    (event.get("type").and_then(Value::as_str) == Some("rate_limit_event"))
        .then(|| event.get("rate_limit_info"))
        .flatten()
}

/// What a report says of extra usage; `None` when it has no field for it.
fn extra_usage(info: &Value) -> Option<ExtraUsage> {
    let field = |name: &str| info.get(name).filter(|v| !v.is_null());
    let status = field("overageStatus");
    let reason = field("overageDisabledReason");
    let using = field("isUsingOverage");
    if status.is_none() && reason.is_none() && using.is_none() {
        return None;
    }
    let lasting = reason
        .and_then(Value::as_str)
        .is_some_and(|r| LASTING_REASONS.contains(&r));
    // Each field is absent, or exactly what is expected; anything else is
    // unknown.
    let not_using = using.is_none_or(|v| v.as_bool() == Some(false));
    let in_use = using.is_some_and(|v| v.as_bool() == Some(true));
    Some(match status.map(Value::as_str) {
        Some(Some("rejected")) if lasting && not_using => ExtraUsage::Off,
        Some(Some("allowed" | "allowed_warning")) if reason.is_none() && (not_using || in_use) => {
            ExtraUsage::On
        }
        None if reason.is_none() && in_use => ExtraUsage::On,
        _ => ExtraUsage::Unknown,
    })
}

/// The names of the fields a report came with, one level down, for the log:
/// never a value.
pub fn claude_report_fields(event: &Value) -> Vec<String> {
    fn is_name(name: &str) -> bool {
        name.len() <= 48
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    }
    let Some(info) = report_of(event).and_then(Value::as_object) else {
        return Vec::new();
    };
    info.iter()
        .filter(|(name, _)| is_name(name))
        .flat_map(|(name, value)| {
            let within = value
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(inner, _)| is_name(inner))
                .map(move |(inner, _)| format!("{name}.{inner}"));
            std::iter::once(name.clone()).chain(within)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_796_600_000, 0).unwrap()
    }

    fn mins(n: i64) -> TimeDelta {
        TimeDelta::minutes(n)
    }

    fn hold(model: &str, window: Option<&str>, at: DateTime<Utc>) -> ModelHold {
        ModelHold {
            model: model.into(),
            window: window.map(str::to_string),
            until: now() + TimeDelta::days(3),
            said: true,
            at,
            over_at: None,
        }
    }

    fn report(info: Value) -> Value {
        json!({"type": "rate_limit_event", "rate_limit_info": info})
    }

    fn heard(info: Value) -> ClaudeReport {
        let mut said = ClaudeReport::default();
        said.hear(&report(info));
        said
    }

    #[test]
    fn a_models_names_are_one_family() {
        for (name, family) in [
            ("fable", Some("fable")),
            ("claude-fable-5-2", Some("fable")),
            ("claude-fable-5-2[1m]", Some("fable")),
            ("Opus[1m]", Some("opus")),
            ("claude-code:haiku", Some("haiku")),
            ("default", None),
            ("opusplan", None),
            ("", None),
        ] {
            assert_eq!(claude_family(name), family, "{name}");
        }
        assert_eq!(family_name("fable"), "Fable");
    }

    #[test]
    fn a_stop_is_one_models_only_when_the_window_and_the_model_are_known() {
        let on = |window: &str, model| stop_reach(Some(window), model);
        assert_eq!(
            on(INCLUDED_WINDOW, Some("claude-fable-5-2")),
            Reach::Model("fable")
        );
        assert_eq!(on(INCLUDED_WINDOW, None), Reach::Plan);
        assert_eq!(on(INCLUDED_WINDOW, Some("default")), Reach::Plan);
        assert_eq!(on("something_new", Some("fable")), Reach::Plan);
        assert_eq!(on("five_hour", Some("fable")), Reach::Plan);
        assert_eq!(stop_reach(None, Some("fable")), Reach::Plan);
        // Named by the window itself, whatever the call ran on.
        assert_eq!(on("seven_day_opus", None), Reach::Model("opus"));
        assert_eq!(on("seven_day_sonnet", Some("opus")), Reach::Model("sonnet"));
    }

    #[test]
    fn a_notice_names_the_model_it_stopped() {
        use ModelNotice::{Credits, Limit};
        for (said, model) in [
            // A made-up example in the form Claude Code uses, its link left out.
            (
                "You've hit your Fable limit · resets Nov 18 at 2pm (Europe/London). Switch to another model, or manage usage credits, to continue.",
                Some(Limit("fable")),
            ),
            ("You\u{2019}ve reached your Fable limit.", Some(Limit("fable"))),
            ("API Error: You've hit your Opus weekly limit", Some(Limit("opus"))),
            ("Fable 5 requires usage credits", Some(Credits("fable"))),
            ("Claude Fable 5.2 requires usage credits · /model", Some(Credits("fable"))),
            ("Opus 5.6 (1M context) requires usage credits", Some(Credits("opus"))),
            ("Fast mode requires usage credits", None),
            ("You've hit your weekly limit · resets 9am", None),
            ("You've hit your session limit. Try Opus: it has no such limit", None),
            ("The banner says you've hit your Fable limit", None),
        ] {
            assert_eq!(claude_model_notice(said), model, "{said}");
        }
    }

    #[test]
    fn a_hold_is_kept_once_for_each_model_and_an_older_copy_never_brings_it_back() {
        let mut holds = Vec::new();
        let first = hold("fable", Some(INCLUDED_WINDOW), now() - mins(60));
        assert!(keep_hold(&mut holds, first.clone(), now()));
        assert!(!keep_hold(&mut holds, first.clone(), now()), "told again");
        assert!(keep_hold(
            &mut holds,
            hold("opus", Some("seven_day_opus"), now()),
            now()
        ));
        assert_eq!(holds.len(), 2);
        // Refused again with no reset said: the one said stands.
        let unsaid = ModelHold {
            until: now() + mins(15),
            said: false,
            ..hold("fable", Some(INCLUDED_WINDOW), now() - mins(30))
        };
        assert!(keep_hold(&mut holds, unsaid, now()));
        assert_eq!((holds[0].until, holds[0].said), (first.until, true));
        assert_eq!(holds[0].at, now() - mins(30));
        // A report with room ends it; its older copy changes nothing.
        let room = [ModelRoom {
            model: "fable",
            window: INCLUDED_WINDOW.into(),
            own: true,
        }];
        assert!(end_holds(&mut holds, &room, now() - mins(10)));
        assert!(!holds[0].live(now()));
        assert!(holds[1].live(now()), "the other model's stands");
        assert!(!keep_hold(&mut holds, first, now()));
        // Refused since: held again.
        let again = hold("fable", Some(INCLUDED_WINDOW), now() - mins(5));
        assert!(keep_hold(&mut holds, again, now()));
        assert!(holds[0].live(now()));
        assert!(!holds[0].live(now() + TimeDelta::days(3)), "its reset");
    }

    #[test]
    fn a_hold_with_no_reset_said_is_tried_again_long_before_it_stops_barring() {
        let unsaid = ModelHold {
            until: now() + mins(15),
            said: false,
            ..hold("fable", Some(INCLUDED_WINDOW), now())
        };
        let later = now() + mins(16);
        assert!(!unsaid.live(later), "the hub tries it again");
        assert!(unsaid.bars(later));
        // Another model's refusal prunes it only once it bars nothing.
        let mut holds = vec![unsaid.clone()];
        assert!(keep_hold(
            &mut holds,
            hold("opus", Some("seven_day_opus"), later),
            later
        ));
        assert_eq!(holds.len(), 2);
        // Refused at that try: held, and barred from then.
        let again = ModelHold {
            until: later + mins(15),
            at: later,
            ..unsaid.clone()
        };
        assert!(keep_hold(&mut holds, again.clone(), later));
        assert_eq!(holds[0], again);
        // Room for it ends both, though it was no longer held.
        let room = [ModelRoom {
            model: "fable",
            window: INCLUDED_WINDOW.into(),
            own: true,
        }];
        let served = later + mins(20);
        assert!(end_holds(&mut holds, &room, served));
        assert!(!holds[0].bars(served));
        assert!(!unsaid.bars(now() + CREDITS_HOLD));
        let said = hold("fable", Some(INCLUDED_WINDOW), now());
        assert_eq!(said.bars_until(), said.until, "a reset that was said");
    }

    #[test]
    fn only_room_on_its_window_since_ends_a_hold() {
        let room = |window: &str, own| {
            [ModelRoom {
                model: "opus",
                window: window.into(),
                own,
            }]
        };
        let ends = |hold: ModelHold, room: &[ModelRoom], began| {
            let mut holds = vec![hold];
            end_holds(&mut holds, room, began)
        };
        let weekly = || hold("opus", Some("seven_day_opus"), now());
        assert!(ends(weekly(), &room("seven_day_opus", false), now()));
        assert!(!ends(weekly(), &room(INCLUDED_WINDOW, true), now()));
        assert!(
            !ends(weekly(), &room("seven_day_opus", true), now() - mins(1)),
            "a call begun before it was refused"
        );
        let credits = || hold("opus", None, now());
        assert!(ends(credits(), &room("seven_day_opus", true), now()));
        assert!(!ends(credits(), &room("seven_day_opus", false), now()));
    }

    #[test]
    fn a_report_shows_room_for_the_models_whose_windows_it_names() {
        let said = heard(json!({
            "status": "rejected", "rateLimitType": "seven_day_opus",
            "unifiedWindows": {
                "five_hour": {"utilization": 0.1},
                "seven_day_opus": {"utilization": 0.99},
                "seven_day_sonnet": {"utilization": 0.4},
                "seven_day_overage_included": {"utilization": 0.5}
            }
        }));
        let models = |model| -> Vec<(&str, bool)> {
            said.room(model).iter().map(|r| (r.model, r.own)).collect()
        };
        let mut on_fable = models(Some("fable"));
        on_fable.sort_unstable();
        assert_eq!(on_fable, [("fable", true), ("sonnet", false)]);
        assert_eq!(
            models(None),
            [("sonnet", false)],
            "whose allowance it is isn't known without the model"
        );
        let full = heard(json!({"status": "allowed", "unifiedWindows": {
            "seven_day_sonnet": {"utilization": 1.0}}}));
        assert!(full.room(Some("sonnet")).is_empty());
    }

    #[test]
    fn extra_usage_is_off_only_for_a_reason_that_lasts() {
        let off = |reason: &str| {
            heard(json!({
                "overageStatus": "rejected", "overageDisabledReason": reason,
                "isUsingOverage": false
            }))
            .extra
        };
        // As recorded.
        assert_eq!(off("org_level_disabled"), Some(ExtraUsage::Off));
        for reason in LASTING_REASONS {
            assert_eq!(off(reason), Some(ExtraUsage::Off), "{reason}");
        }
        for reason in [
            "org_level_disabled_until",
            "org_spend_cap_reached",
            "out_of_credits",
            "member_zero_credit_limit",
            "overage_not_provisioned",
            "fetch_error",
            "unknown",
            "something_new",
        ] {
            assert_eq!(off(reason), Some(ExtraUsage::Unknown), "{reason}");
        }
    }

    /// No report with extra usage on has been recorded: these are the names
    /// of the fields and values in Claude Code's own program text, not an
    /// example of one. Anything that isn't exactly so reads as unknown.
    #[test]
    fn extra_usage_is_on_when_allowed_or_in_use() {
        for info in [
            json!({"overageStatus": "allowed", "isUsingOverage": false}),
            json!({"overageStatus": "allowed_warning", "isUsingOverage": true}),
            json!({"overageStatus": "allowed"}),
            json!({"isUsingOverage": true}),
        ] {
            assert_eq!(heard(info.clone()).extra, Some(ExtraUsage::On), "{info}");
        }
        for info in [
            json!({"overageStatus": "Allowed"}),
            json!({"overageStatus": true}),
            json!({"overageStatus": "allowed", "isUsingOverage": "yes"}),
            json!({"overageStatus": "allowed", "overageDisabledReason": "org_level_disabled"}),
            json!({"overageStatus": "rejected"}),
            json!({"overageStatus": "rejected", "overageDisabledReason": "org_level_disabled",
                   "isUsingOverage": true}),
            json!({"overageDisabledReason": "org_level_disabled"}),
            json!({"isUsingOverage": false}),
        ] {
            assert_eq!(
                heard(info.clone()).extra,
                Some(ExtraUsage::Unknown),
                "{info}"
            );
        }
    }

    #[test]
    fn a_report_without_the_field_says_nothing_of_extra_usage() {
        assert_eq!(heard(json!({"status": "allowed"})).extra, None);
        assert_eq!(heard(json!({"overageStatus": null})).extra, None);
        let mut round = heard(json!({"overageStatus": "allowed"}));
        round.hear(&report(json!({"status": "allowed"})));
        assert_eq!(
            round.extra,
            Some(ExtraUsage::On),
            "kept from the same round"
        );
        round.hear(&json!({"type": "result", "rate_limit_info": {"overageStatus": "x"}}));
        assert_eq!(round.extra, Some(ExtraUsage::On), "no report");
    }

    #[test]
    fn a_reading_of_extra_usage_is_trusted_for_fifteen_minutes() {
        let read = ExtraUsageRead {
            state: ExtraUsage::Off,
            at: now(),
        };
        assert_eq!(read.as_of(now() + mins(15)), ExtraUsage::Off);
        assert_eq!(read.as_of(now() + mins(16)), ExtraUsage::Unknown);
        assert_eq!(read.as_of(now() - mins(1)), ExtraUsage::Unknown);
    }

    #[test]
    fn a_reports_fields_are_named_without_their_values() {
        let mut fields = claude_report_fields(&report(json!({
            "status": "allowed",
            "kim@example.com": 1,
            "unifiedWindows": {"five_hour": {"utilization": 0.25}}
        })));
        fields.sort_unstable();
        assert_eq!(
            fields,
            ["status", "unifiedWindows", "unifiedWindows.five_hour"]
        );
        assert!(claude_report_fields(&json!({"type": "result"})).is_empty());
    }
}
