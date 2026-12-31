//! Why a subscription call was not served, as a login reports it.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use workforce_agent::llm::failover::{SUBSCRIPTION_UNAVAILABLE_MARKER, UNSUPPORTED_REQUEST_MARKER};
use workforce_common::subscription::SubscriptionRoute;

use super::resolve::NoLogin;

/// Why a subscription call was not served. Every variant but
/// [`Self::Unsupported`] is about the payer's login, not the model, and
/// carries [`SUBSCRIPTION_UNAVAILABLE_MARKER`] so the chain moves on without
/// cooling the provider for anyone else.
#[derive(Debug, thiserror::Error)]
pub enum SubscriptionError {
    #[error(
        "{}: the chatgpt provider is off on this hub ([subscription] chatgpt_direct = false)",
        SUBSCRIPTION_UNAVAILABLE_MARKER
    )]
    Disabled,
    #[error("{marker}: {0}", marker = SUBSCRIPTION_UNAVAILABLE_MARKER)]
    NoLogin(NoLogin),
    #[error("{}: {login} is at its usage limit{}{}", SUBSCRIPTION_UNAVAILABLE_MARKER, for_model(.model), until_suffix(.until))]
    LimitReached {
        login: String,
        until: Option<DateTime<Utc>>,
        /// The one model it is at its limit for; `None` for all of them.
        model: Option<String>,
    },
    #[error(
        "{}: {login} must be signed in again: {reason}",
        SUBSCRIPTION_UNAVAILABLE_MARKER
    )]
    LoginInvalid { login: String, reason: String },
    #[error(
        "{}: {login} could not be refreshed: {reason}",
        SUBSCRIPTION_UNAVAILABLE_MARKER
    )]
    RefreshFailed { login: String, reason: String },
    #[error(
        "{}: {model} is not served on a ChatGPT plan{}: {detail}",
        SUBSCRIPTION_UNAVAILABLE_MARKER,
        for_login(.login)
    )]
    ModelNotInPlan {
        model: String,
        login: Option<String>,
        detail: String,
    },
    #[error("{}: {login} was refused: {detail}", SUBSCRIPTION_UNAVAILABLE_MARKER)]
    Forbidden { login: String, detail: String },
    /// The provider refused the login's account: its organisation turned
    /// Claude Code off, or it is on hold. Never retried on the same login.
    #[error(
        "{}: {login}{} was refused: {reason}. The provider said: {detail}",
        SUBSCRIPTION_UNAVAILABLE_MARKER,
        who_suffix(.who)
    )]
    AccountRefused {
        login: String,
        /// Whose account: "kim@example.com, Acme", when known.
        who: Option<String>,
        reason: String,
        detail: String,
    },
    /// The sign-in of one of the person's own accounts couldn't be read
    /// from where Desk keeps it: passed over until `until`, the next login
    /// serving meanwhile.
    #[error(
        "{}: the sign-in of one of your Claude accounts{} couldn't be read just now; it is read again after {}",
        SUBSCRIPTION_UNAVAILABLE_MARKER,
        who_suffix(.who),
        .until.format("%H:%M UTC")
    )]
    SignInUnreadable {
        who: Option<String>,
        until: DateTime<Utc>,
    },
    #[error("{marker}: {0}", marker = UNSUPPORTED_REQUEST_MARKER)]
    Uncarried(String),
    #[error(
        "{}: every {} slot on this hub stayed busy for {}s",
        SUBSCRIPTION_UNAVAILABLE_MARKER,
        .route.label(),
        .waited.as_secs()
    )]
    Busy {
        route: SubscriptionRoute,
        waited: Duration,
    },
}

/// How long a throttled login cools when the backend names no wait.
pub const THROTTLE_COOLDOWN: TimeDelta = TimeDelta::minutes(1);

fn until_suffix(until: &Option<DateTime<Utc>>) -> String {
    until
        .map(|t| format!(" until {}", t.to_rfc3339()))
        .unwrap_or_default()
}

/// " for Fable", when one model alone is at its limit.
fn for_model(model: &Option<String>) -> String {
    model
        .as_ref()
        .map(|model| format!(" for {}", workforce_common::model_limit::family_name(model)))
        .unwrap_or_default()
}

fn who_suffix(who: &Option<String>) -> String {
    who.as_ref()
        .map(|who| format!(" ({who})"))
        .unwrap_or_default()
}

fn for_login(login: &Option<String>) -> String {
    login
        .as_ref()
        .map(|login| format!(" for {login}"))
        .unwrap_or_default()
}
