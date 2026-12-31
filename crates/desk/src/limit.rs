//! A Claude Code turn that ended on an API error, read from what Claude Code
//! itself says of it rather than from the words of a reply.
//!
//! Verified on CLI 2.1.319, in a throwaway home with a stand-in API that
//! answers 429:
//! - A turn ended by an API error fires `StopFailure`, never `Stop`. Its
//!   payload has the usual `session_id`, `transcript_path`, `cwd`, plus
//!   `error` (one of `rate_limit`, `authentication_failed`, `billing_error`,
//!   `overloaded`, `server_error`, …), sometimes `error_details`, and
//!   `last_assistant_message`, the error as the terminal shows it.
//! - On a subscription sign-in at its plan's limit, `error` is `rate_limit`
//!   and the message reads "You've hit your 5-hour limit · resets 9am
//!   (Europe/London)". On an API key, or a refusal that isn't the plan's
//!   own (an organization's rate limit, a transient 429), `error` is
//!   `rate_limit` too but the message is "API Error: Request rejected
//!   (429) · …". So `rate_limit` alone is not a full plan.
//! - The transcript line for the error is written after the hook fires:
//!   `isApiErrorMessage`, `apiError: "usage_limit_reached"` (only for the
//!   plan's own limit) and `quotaLimits` / `apiErrorParams.rate_limit_info`
//!   with `rateLimitType` (`five_hour`, `seven_day`, …) and `resetsAt`, in
//!   epoch seconds. That is where the exact reset is read from.

use chrono::{DateTime, Utc};
use serde_json::Value;
use workforce_common::model_limit::{
    claude_model_notice, family_name, stop_reach, ModelNotice, INCLUDED_WINDOW,
};

/// The plan's own limit stopped a turn: which window, and when it resets
/// when Claude Code said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitHit {
    /// Claude Code's `rateLimitType`: `five_hour`, `seven_day`,
    /// `seven_day_opus`, … None when only the message was seen.
    pub window: Option<String>,
    pub resets_at: Option<DateTime<Utc>>,
    /// When Claude Code wrote the refusal, as its transcript line says.
    /// None when it is heard as it happens (a hook): now.
    /// A line read again later (a restart, a transcript re-read) keeps its
    /// own time, so it is never taken for a fresh refusal.
    pub at: Option<DateTime<Utc>>,
    /// The model the refused call ran on: the one the message names, else
    /// the last reply's. None when neither is known.
    pub model: Option<ModelNotice>,
}

/// How a turn ended that didn't end well, as Claude Code reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnFailure {
    /// On the plan's limit: the account is full until it resets.
    Limit(LimitHit),
    /// On another API error (`StopFailure`'s `error`): the turn failed, the
    /// account isn't full.
    Failed(String),
}

/// What a limit window stops: the shared rule of the hub and Desk.
pub use workforce_common::usage::Reach;

/// What the window Claude Code names stops. None named (only the message
/// was seen), and any name not known, is the plan's.
pub fn reach_of(window: Option<&str>) -> Reach {
    workforce_common::usage::window_reach(window)
}

/// The non-plan window a limit message names, from its opening only.
pub fn window_in_words(said: &str) -> Option<&'static str> {
    workforce_common::usage::claude_notice_window(said)
}

/// Whether a message says extra usage (pay-as-you-go credits) is spent.
pub fn says_extra_usage(said: &str) -> bool {
    window_in_words(said) == Some("overage")
}

impl LimitHit {
    /// What this limit stops: one model alone where both its window and the
    /// model are known, or where the message says the model needs usage
    /// credits and names no window of the plan's own.
    pub fn reach(&self) -> Reach {
        let window = self.window.as_deref();
        match (
            stop_reach(window, self.model.map(ModelNotice::family)),
            self.model,
        ) {
            (Reach::Model(model), _) => Reach::Model(model),
            (reach, Some(ModelNotice::Credits(model)))
                if window.is_none() || reach == Reach::Credit =>
            {
                Reach::Model(model)
            }
            (reach, _) => reach,
        }
    }

    /// The limit a message names: its window when it is not the plan's, the
    /// model when it names one, and no reset (words give none that is read).
    pub fn in_words(said: &str) -> LimitHit {
        let model = claude_model_notice(said);
        let own = matches!(model, Some(ModelNotice::Limit(_))).then_some(INCLUDED_WINDOW);
        LimitHit {
            window: window_in_words(said).or(own).map(str::to_string),
            resets_at: None,
            at: None,
            model,
        }
    }

    /// Its window's length in minutes, as the plan readings say it: the
    /// plan's own 5-hour and weekly windows only. A model's own weekly
    /// limit (`seven_day_opus`, `seven_day_sonnet`) isn't the plan's weekly
    /// window, and has none.
    pub fn minutes(&self) -> Option<u32> {
        match self.window.as_deref()? {
            "five_hour" => Some(300),
            "seven_day" => Some(10_080),
            _ => None,
        }
    }
}

/// The `error` Desk keeps for a turn the provider ended by refusing the
/// login's account itself (Claude Code's `oauth_org_not_allowed`, a 403
/// `permission_error`, or its words for an account on hold): the login
/// can't serve until it is put right, whatever its plan's room.
pub const ACCOUNT_REFUSED: &str = "account_refused";

/// Claude Code's own codes for a refusal of the account itself.
const REFUSAL_CODES: &[&str] = &[
    "oauth_org_not_allowed",
    "oauth_not_allowed_for_organization",
];

impl TurnFailure {
    pub fn limit(&self) -> Option<&LimitHit> {
        match self {
            TurnFailure::Limit(hit) => Some(hit),
            TurnFailure::Failed(_) => None,
        }
    }

    /// Whether the provider refused the login's account itself.
    pub fn refused(&self) -> bool {
        matches!(self, TurnFailure::Failed(e) if e == ACCOUNT_REFUSED)
    }

    /// How it failed, in plain words, as its card and its boss read it.
    pub fn said(&self) -> String {
        match self {
            TurnFailure::Limit(hit) => match hit.reach() {
                Reach::Model(model) => {
                    format!("It stopped on its login's limit for {}", family_name(model))
                }
                Reach::Plan | Reach::Credit => "It stopped on its plan's usage limit".into(),
            },
            TurnFailure::Failed(_) if self.refused() => {
                "The provider turned its account away".into()
            }
            TurnFailure::Failed(e) => match code_words(e) {
                Some(words) => words.into(),
                // A code Desk doesn't know, or Codex's own words.
                None if !e.contains(char::is_whitespace) => format!("Its turn failed ({e})"),
                None => e.clone(),
            },
        }
    }
}

/// What Claude Code's `StopFailure` code stands for, in plain words.
fn code_words(code: &str) -> Option<&'static str> {
    Some(match code {
        "rate_limit" => "The provider limited its requests for now",
        "overloaded" => "The provider was overloaded",
        "server_error" => "The provider had a server error",
        "authentication_failed" => "Its sign-in was refused",
        "billing_error" => "Its account has a billing problem",
        "invalid_request" => "The provider refused its request",
        "max_output_tokens" => "Its reply ran past the most it may write",
        "unknown" => "Its turn failed",
        _ => return None,
    })
}

/// Why the provider refused a login, in plain words, from what the turn
/// said: its words when they name it, else the organisation's switch (the
/// refusal Claude Code's codes stand for).
pub fn refusal_reason(said: Option<&str>) -> &'static str {
    said.and_then(workforce_common::usage::claude_account_refusal)
        .unwrap_or("its organisation has turned off Claude Code access")
}

/// What a `StopFailure` says: its `error`, and the message it showed.
pub fn of_stop_failure(error: &str, said: Option<&str>) -> TurnFailure {
    let model = said.and_then(claude_model_notice);
    let limit = matches!(model, Some(ModelNotice::Credits(_)))
        || (error == "rate_limit"
            && (model.is_some()
                || said.is_some_and(|s| says_plan_limit(s) || says_extra_usage(s))));
    if limit {
        return TurnFailure::Limit(LimitHit::in_words(said.unwrap_or_default()));
    }
    let refused = REFUSAL_CODES.contains(&error)
        || said.is_some_and(|s| workforce_common::usage::claude_account_refusal(s).is_some());
    TurnFailure::Failed(match refused {
        true => ACCOUNT_REFUSED.into(),
        false => error.to_string(),
    })
}

/// Whether Claude Code's message says the plan's own limit was reached:
/// "You've hit your session limit · resets 9am", "You've hit your weekly
/// limit", "Claude AI usage limit reached". Not a 429 it reports as
/// "Request rejected", which can be another limit, or passing.
pub fn says_plan_limit(said: &str) -> bool {
    let s = said.trim().to_lowercase();
    let s = s.replace('’', "'");
    s.starts_with("you've hit your")
        || s.starts_with("you have hit your")
        || s.contains("usage limit reached")
        || s.contains("limit · resets")
        // Older wordings: "5-hour limit reached ∙ resets 3pm".
        || s.contains("limit reached ∙ resets")
}

/// How a turn ended as one transcript line says, when the line is Claude
/// Code's API error: the plan's own limit (`apiError: "usage_limit_reached"`,
/// or a `quotaLimits` refusal), with its window and reset; else a failed
/// turn, whatever its words say (an organization's or a passing 429 reads
/// "rate limit" too). None for any other line.
pub fn in_transcript_line(v: &Value) -> Option<TurnFailure> {
    if v.get("isApiErrorMessage").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let quota = v.get("quotaLimits").filter(|q| q.is_object());
    let info = v.pointer("/apiErrorParams/rate_limit_info");
    let plan = v.get("apiError").and_then(Value::as_str) == Some("usage_limit_reached")
        || quota.is_some_and(|q| q.get("status").and_then(Value::as_str) == Some("rejected"));
    let said = v.pointer("/message/content/0/text").and_then(Value::as_str);
    let model = said.and_then(claude_model_notice);
    let at = v
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.to_utc());
    // A model that needs usage credits: its line may not mark a plan's limit.
    if !plan && matches!(model, Some(ModelNotice::Credits(_))) {
        return Some(TurnFailure::Limit(LimitHit {
            at,
            ..LimitHit::in_words(said.unwrap_or_default())
        }));
    }
    if !plan {
        let error = v.get("error").and_then(Value::as_str).unwrap_or("unknown");
        let code = v.get("apiErrorCode").and_then(Value::as_str);
        let refused = REFUSAL_CODES.contains(&error)
            || code.is_some_and(|c| REFUSAL_CODES.contains(&c))
            || said.is_some_and(|s| workforce_common::usage::claude_account_refusal(s).is_some());
        return Some(TurnFailure::Failed(match refused {
            true => ACCOUNT_REFUSED.to_string(),
            false => error.to_string(),
        }));
    }
    let field = |k: &str| [info, quota].into_iter().flatten().find_map(|o| o.get(k));
    Some(TurnFailure::Limit(LimitHit {
        window: field("rateLimitType")
            .and_then(Value::as_str)
            .map(str::to_string),
        resets_at: field("resetsAt")
            .and_then(Value::as_i64)
            .and_then(|s| DateTime::from_timestamp(s, 0)),
        at,
        model,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_said_in_plain_words_never_as_a_code_desk_knows() {
        let said = |e: &str| TurnFailure::Failed(e.into()).said();
        assert_eq!(
            said("rate_limit"),
            "The provider limited its requests for now"
        );
        assert_eq!(said("server_error"), "The provider had a server error");
        assert_eq!(said("unknown"), "Its turn failed");
        assert_eq!(said("new_code"), "Its turn failed (new_code)");
        assert_eq!(said("stream disconnected"), "stream disconnected");
        assert_eq!(
            said(ACCOUNT_REFUSED),
            "The provider turned its account away"
        );
    }

    #[test]
    fn a_refusal_of_the_account_itself_is_told_from_a_limit_and_other_failures() {
        // The line Claude Code wrote at 18:53 on 19 Nov, as it stands.
        let line: Value = serde_json::from_str(
            r#"{"type":"assistant","timestamp":"2026-11-19T18:53:01.765Z","message":{"model":"<synthetic>","role":"assistant","content":[{"type":"text","text":"Your organization has disabled Claude subscription access for Claude Code · Use an Anthropic API key instead, or ask your admin to enable access"}]},"error":"oauth_org_not_allowed","isApiErrorMessage":true,"apiErrorStatus":403,"apiErrorCode":"oauth_not_allowed_for_organization","apiErrorType":"permission_error"}"#,
        )
        .unwrap();
        let f = in_transcript_line(&line).unwrap();
        assert!(f.refused(), "{f:?}");
        assert!(f.limit().is_none());
        // Its code alone, and its words alone, say the same.
        assert!(of_stop_failure("oauth_org_not_allowed", None).refused());
        assert!(of_stop_failure(
            "unknown",
            Some("Your organization has disabled Claude subscription access for Claude Code")
        )
        .refused());
        assert_eq!(
            refusal_reason(Some("Your account is on hold")),
            "the account is on hold"
        );
        assert_eq!(
            refusal_reason(None),
            "its organisation has turned off Claude Code access"
        );
        // A server error, and narration that quotes a refusal, aren't one.
        assert!(!of_stop_failure("server_error", None).refused());
        assert!(!of_stop_failure(
            "server_error",
            Some("Earlier it said: your organization has disabled claude subscription access")
        )
        .refused());
        // The plan's own limit stays the limit.
        assert!(
            of_stop_failure("rate_limit", Some("You've hit your weekly limit"))
                .limit()
                .is_some()
        );
    }

    #[test]
    fn only_the_plans_own_windows_have_a_length() {
        let hit = |w: &str| LimitHit {
            window: Some(w.into()),
            resets_at: None,
            at: None,
            model: None,
        };
        assert_eq!(hit("five_hour").minutes(), Some(300));
        assert_eq!(hit("seven_day").minutes(), Some(10_080));
        assert_eq!(hit("seven_day_opus").minutes(), None);
        assert_eq!(hit("seven_day_sonnet").minutes(), None);
    }

    #[test]
    fn only_the_plans_own_limit_is_a_limit() {
        // The message a subscription sign-in shows at its plan's limit.
        assert_eq!(
            of_stop_failure(
                "rate_limit",
                Some("You've hit your 5-hour limit · resets 9am (Europe/London)")
            ),
            TurnFailure::Limit(LimitHit {
                window: None,
                resets_at: None,
                at: None,
                model: None,
            })
        );
        assert!(
            of_stop_failure("rate_limit", Some("You’ve hit your weekly limit"))
                .limit()
                .is_some()
        );
        assert!(of_stop_failure(
            "rate_limit",
            Some("Claude AI usage limit reached|1792137600")
        )
        .limit()
        .is_some());
        // A 429 that isn't the plan's: the turn failed, the plan isn't full.
        assert_eq!(
            of_stop_failure(
                "rate_limit",
                Some("API Error: Request rejected (429) · This request would exceed your account's rate limit.")
            ),
            TurnFailure::Failed("rate_limit".into())
        );
        assert_eq!(
            of_stop_failure("rate_limit", None),
            TurnFailure::Failed("rate_limit".into())
        );
        assert_eq!(
            of_stop_failure("overloaded", Some("You've hit your limit")),
            TurnFailure::Failed("overloaded".into())
        );
    }

    #[test]
    fn every_wording_of_a_stop_is_one_once_claude_code_marks_it_and_only_then() {
        let line = |said: &str, marked: bool| {
            let content = serde_json::json!([{ "type": "text", "text": said }]);
            match marked {
                true => serde_json::json!({
                    "type": "assistant", "isApiErrorMessage": true,
                    "apiError": "usage_limit_reached", "error": "rate_limit",
                    "message": { "content": content },
                }),
                false => serde_json::json!({
                    "type": "assistant", "message": { "content": content },
                }),
            }
        };
        // Whether its failed-turn event is enough; else its transcript's
        // line, written just after, says it was the plan's.
        for (said, event) in [
            // Claude Code from 2.1.312.
            (
                "You've hit your 5-hour limit · resets 9am (Europe/London)",
                true,
            ),
            // Before 2.1.312.
            ("You've hit your session limit · resets 9am", true),
            // As its transcripts have it: 2.1.310 to 2.1.358, and one
            // model's in 2.1.337 to 2.1.341.
            ("You’ve hit your weekly limit · resets Fri 9am", true),
            ("You've hit your Fable limit · resets Fri 9am", true),
            ("You've hit your Opus limit · resets Nov 16, 9am", true),
            ("You've hit your limit", true),
            // Older wordings this rule already read.
            ("You have hit your weekly limit", true),
            ("5-hour limit reached ∙ resets 3pm", true),
            ("Claude AI usage limit reached|1792137600", true),
            // Its other notices (`USAGE_LIMIT_OPENINGS` in hub-core).
            ("You're out of extra usage · resets Dec 1, 12am (UTC)", true),
            (
                "You're out of usage credits. Switch to another model to continue.",
                true,
            ),
            (
                "You've reached your Fable limit. Switch to another model to continue.",
                true,
            ),
            ("Your org is out of usage · contact your admin", false),
            ("A wording not seen yet", false),
        ] {
            let heard = of_stop_failure("rate_limit", Some(said));
            assert_eq!(heard.limit().is_some(), event, "{said}");
            let marked = in_transcript_line(&line(said, true)).unwrap();
            assert!(marked.limit().is_some(), "{said}");
            assert_eq!(in_transcript_line(&line(said, false)), None, "{said}");
        }
    }

    #[test]
    fn only_the_plans_own_windows_stop_the_plan() {
        assert_eq!(reach_of(None), Reach::Plan);
        assert_eq!(reach_of(Some("five_hour")), Reach::Plan);
        assert_eq!(reach_of(Some("seven_day")), Reach::Plan);
        assert_eq!(reach_of(Some("seven_day_opus")), Reach::Model("opus"));
        assert_eq!(reach_of(Some("seven_day_sonnet")), Reach::Model("sonnet"));
        for credit in ["overage", "extra_usage", "monthly", "spend_limit"] {
            assert_eq!(reach_of(Some(credit)), Reach::Credit, "{credit}");
        }
        // Not known: the plan's, fail closed.
        for unknown in ["seven_day_haiku", "weekly", "something_new"] {
            assert_eq!(reach_of(Some(unknown)), Reach::Plan, "{unknown}");
        }
    }

    #[test]
    fn a_limit_message_names_the_window_when_it_is_not_the_plans() {
        let words = |said: &str| of_stop_failure("rate_limit", Some(said));
        let window = |f: TurnFailure| f.limit().and_then(|l| l.window.clone());
        assert_eq!(
            window(words(
                "You're out of extra usage · resets Dec 1, 12am (UTC)"
            )),
            Some("overage".into())
        );
        assert_eq!(
            window(words("You've hit your Opus limit · resets Nov 16, 9am")),
            Some("seven_day_opus".into())
        );
        assert_eq!(
            window(words("You've hit your session limit · resets 9am")),
            None
        );
        assert_eq!(window(words("You've hit your weekly limit")), None);
        // A plan limit that mentions extra usage as an option is the plan's.
        assert_eq!(
            window(words(
                "You've hit your session limit · resets 9am · /extra-usage to keep going"
            )),
            None
        );
    }

    #[test]
    fn a_stop_is_one_models_when_its_message_or_the_last_reply_says_which() {
        let words = |error: &str, said: &str| {
            of_stop_failure(error, Some(said))
                .limit()
                .map(LimitHit::reach)
        };
        assert_eq!(
            words("rate_limit", "You've hit your Fable limit · resets Tue 4am"),
            Some(Reach::Model("fable"))
        );
        // Its other wording, which the event alone is enough for too: that
        // model's, never the plan's, and only as a rate limit.
        let reached = "You've reached your Fable limit. Switch to another model to continue.";
        assert_eq!(words("rate_limit", reached), Some(Reach::Model("fable")));
        assert_eq!(words("unknown", reached), None);
        assert_eq!(
            words("rate_limit", "You've hit your weekly limit"),
            Some(Reach::Plan)
        );
        // Needs usage credits, whatever Claude Code calls the error.
        for error in ["rate_limit", "billing_error", "unknown"] {
            assert_eq!(
                words(error, "Fable 5 requires usage credits"),
                Some(Reach::Model("fable")),
                "{error}"
            );
        }
        assert_eq!(words("unknown", "Fable 5 needs a rest"), None);

        let hit = |window: Option<&str>, model| LimitHit {
            window: window.map(str::to_string),
            resets_at: None,
            at: None,
            model,
        };
        let ran_on = Some(ModelNotice::Limit("fable"));
        let credits = Some(ModelNotice::Credits("fable"));
        for (window, model, reach) in [
            (Some(INCLUDED_WINDOW), ran_on, Reach::Model("fable")),
            (Some(INCLUDED_WINDOW), None, Reach::Plan),
            (Some("seven_day_opus"), None, Reach::Model("opus")),
            (Some("something_new"), ran_on, Reach::Plan),
            (Some("five_hour"), ran_on, Reach::Plan),
            (None, ran_on, Reach::Plan),
            (None, credits, Reach::Model("fable")),
            (Some("overage"), credits, Reach::Model("fable")),
            (Some("overage"), ran_on, Reach::Credit),
            // The plan's own window is spent, whatever else it says.
            (Some("five_hour"), credits, Reach::Plan),
        ] {
            assert_eq!(hit(window, model).reach(), reach, "{window:?} {model:?}");
        }
        assert_eq!(
            TurnFailure::Limit(hit(None, credits)).said(),
            "It stopped on its login's limit for Fable"
        );
    }

    #[test]
    fn a_transcript_stop_on_extra_usage_is_not_the_plans() {
        // As Claude Code writes a refusal once the plan's windows are
        // spent and the month's extra usage with them: reset on 1 Dec.
        let line: Value = serde_json::from_str(
            r#"{"type":"assistant","isApiErrorMessage":true,"apiError":"usage_limit_reached",
            "apiErrorParams":{"rate_limit_info":{"status":"rejected","resetsAt":1795996800,
            "rateLimitType":"overage","overageStatus":"rejected","isUsingOverage":true}},
            "quotaLimits":{"status":"rejected","resetsAt":1795996800,"rateLimitType":"overage"},
            "error":"rate_limit"}"#,
        )
        .unwrap();
        let hit = in_transcript_line(&line).unwrap().limit().cloned().unwrap();
        assert_eq!(hit.resets_at, DateTime::from_timestamp(1_795_996_800, 0));
        assert_eq!(hit.reach(), Reach::Credit);
        let opus: Value = serde_json::from_str(
            r#"{"type":"assistant","isApiErrorMessage":true,"apiError":"usage_limit_reached",
            "quotaLimits":{"status":"rejected","resetsAt":1794000000,"rateLimitType":"seven_day_opus"}}"#,
        )
        .unwrap();
        let hit = in_transcript_line(&opus).unwrap().limit().cloned().unwrap();
        assert_eq!(hit.reach(), Reach::Model("opus"));
    }

    #[test]
    fn the_transcript_says_which_window_and_when_it_resets() {
        // As Claude Code 2.1.319 wrote it, on a subscription sign-in.
        let line: Value = serde_json::from_str(
            r#"{"type":"assistant","isApiErrorMessage":true,"apiError":"usage_limit_reached",
            "apiErrorParams":{"rate_limit_info":{"status":"rejected","resetsAt":1792137600,
            "rateLimitType":"five_hour","overageStatus":"rejected",
            "overageDisabledReason":"org_level_disabled","isUsingOverage":false}},
            "quotaLimits":{"status":"rejected","resetsAt":1792137600,
            "unifiedRateLimitFallbackAvailable":false,"rateLimitType":"five_hour",
            "overageStatus":"rejected","overageDisabledReason":"org_level_disabled",
            "isUsingOverage":false},"error":"rate_limit","errorDetails":null,
            "message":{"content":[{"type":"text","text":"You've hit your session limit · resets 9am (Europe/London)"}]}}"#,
        )
        .unwrap();
        assert_eq!(
            in_transcript_line(&line),
            Some(TurnFailure::Limit(LimitHit {
                window: Some("five_hour".into()),
                resets_at: DateTime::from_timestamp(1_792_137_600, 0),
                at: None,
                model: None,
            }))
        );
        // The line's own time is the refusal's: read again later (after a
        // restart), it is as old as it is.
        let mut stamped = line.clone();
        stamped["timestamp"] = "2026-11-13T08:15:59.099Z".into();
        let hit = in_transcript_line(&stamped)
            .unwrap()
            .limit()
            .cloned()
            .unwrap();
        assert_eq!(
            hit.at,
            Some(
                DateTime::parse_from_rfc3339("2026-11-13T08:15:59.099Z")
                    .unwrap()
                    .to_utc()
            )
        );
        // An API key's 429, as 2.1.319 wrote it: a failed turn, never the
        // plan's limit, whatever its words.
        let key: Value = serde_json::from_str(
            r#"{"type":"assistant","isApiErrorMessage":true,"apiError":null,
            "apiErrorParams":null,"quotaLimits":null,"error":"rate_limit","apiErrorStatus":429,
            "message":{"content":[{"type":"text","text":"API Error: Request rejected (429) · This request would exceed your account's rate limit."}]}}"#,
        )
        .unwrap();
        assert_eq!(
            in_transcript_line(&key),
            Some(TurnFailure::Failed("rate_limit".into()))
        );
        // A reply, not an error.
        let reply: Value = serde_json::from_str(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"You've hit your usage limit"}]}}"#,
        )
        .unwrap();
        assert_eq!(in_transcript_line(&reply), None);
    }
}
