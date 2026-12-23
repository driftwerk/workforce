//! Counts of the requests this hub refuses, for alerts on spikes (DW-788).
//!
//! Rendered straight into `/api/metrics` from plain atomics, for the reason
//! [`crate::health_gauges`] gives, and every series is there from the start,
//! so a first refusal reads as an increase. No label names an account or an
//! address: the `sentinel.audit` lines do that, by digest.

use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;

/// What was refused, one series each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A response of 401.
    Unauthorized,
    /// A response of 429.
    RateLimited,
    /// A wrong password, or no such account.
    SignIn,
    /// A webhook whose signature didn't verify.
    GitHubWebhook,
    LinearWebhook,
    HubSpotWebhook,
    /// A pairing code that doesn't exist or has expired.
    PairingNotFound,
    /// A pairing request over its limits.
    PairingLimited,
    /// A lockout beginning.
    CredentialLockout,
    AddressLockout,
    AccountLockout,
    PairingRequestLockout,
    PairingPollLockout,
}

/// Every refusal. A metric's series sit together, as the exposition format
/// asks.
const ALL: [Refusal; 13] = {
    use Refusal::*;
    [
        Unauthorized,
        RateLimited,
        SignIn,
        GitHubWebhook,
        LinearWebhook,
        HubSpotWebhook,
        PairingNotFound,
        PairingLimited,
        CredentialLockout,
        AddressLockout,
        AccountLockout,
        PairingRequestLockout,
        PairingPollLockout,
    ]
};

/// How often each refusal has happened in one process, in the order of
/// [`ALL`].
struct Counts([AtomicU64; ALL.len()]);

static COUNTS: Counts = Counts::new();

impl Counts {
    const fn new() -> Self {
        Self([const { AtomicU64::new(0) }; ALL.len()])
    }

    fn add(&self, refusal: Refusal) {
        debug_assert!(ALL.contains(&refusal), "{refusal:?} is missing from ALL");
        if let Some((_, count)) = ALL.iter().zip(&self.0).find(|(each, _)| **each == refusal) {
            count.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn render(&self) -> String {
        let mut typed = "";
        ALL.iter()
            .zip(&self.0)
            .fold(String::new(), |mut out, (refusal, count)| {
                let (metric, labels) = refusal.series();
                if metric != typed {
                    typed = metric;
                    let _ = writeln!(out, "# TYPE {metric} counter");
                }
                let _ = writeln!(out, "{metric}{labels} {}", count.load(Ordering::Relaxed));
                out
            })
    }
}

impl Refusal {
    /// The metric it moves, and that metric's one label.
    const fn series(self) -> (&'static str, &'static str) {
        match self {
            Self::Unauthorized => ("workforce_http_refused", r#"{status="401"}"#),
            Self::RateLimited => ("workforce_http_refused", r#"{status="429"}"#),
            Self::SignIn => ("workforce_sign_in_failed", ""),
            Self::GitHubWebhook => ("workforce_webhook_refused", r#"{source="github"}"#),
            Self::LinearWebhook => ("workforce_webhook_refused", r#"{source="linear"}"#),
            Self::HubSpotWebhook => ("workforce_webhook_refused", r#"{source="hubspot"}"#),
            Self::PairingNotFound => ("workforce_pairing_refused", r#"{reason="not_found"}"#),
            Self::PairingLimited => ("workforce_pairing_refused", r#"{reason="limited"}"#),
            Self::CredentialLockout => (
                "workforce_limit_lockouts",
                r#"{limit="sign_in_credential"}"#,
            ),
            Self::AddressLockout => ("workforce_limit_lockouts", r#"{limit="sign_in_address"}"#),
            Self::AccountLockout => ("workforce_limit_lockouts", r#"{limit="sign_in_account"}"#),
            Self::PairingRequestLockout => {
                ("workforce_limit_lockouts", r#"{limit="pairing_request"}"#)
            }
            Self::PairingPollLockout => ("workforce_limit_lockouts", r#"{limit="pairing_poll"}"#),
        }
    }

    pub fn count(self) {
        COUNTS.add(self);
    }

    fn of(status: StatusCode) -> Option<Self> {
        match status {
            StatusCode::UNAUTHORIZED => Some(Self::Unauthorized),
            StatusCode::TOO_MANY_REQUESTS => Some(Self::RateLimited),
            _ => None,
        }
    }

    fn of_pairing(status: StatusCode) -> Option<Self> {
        match status {
            StatusCode::NOT_FOUND => Some(Self::PairingNotFound),
            StatusCode::TOO_MANY_REQUESTS => Some(Self::PairingLimited),
            _ => None,
        }
    }
}

/// The counts as Prometheus exposition lines.
pub fn render() -> String {
    COUNTS.render()
}

/// Counts every 401 and 429 the routes under it answer. Goes once over the
/// whole gateway, so no response is counted twice.
pub async fn count_refused(request: Request, next: Next) -> Response {
    counted(next.run(request).await, Refusal::of)
}

/// Counts every 404 and 429 the device pairing routes answer.
pub async fn count_pairing_refused(request: Request, next: Next) -> Response {
    counted(next.run(request).await, Refusal::of_pairing)
}

fn counted(response: Response, refusal: fn(StatusCode) -> Option<Refusal>) -> Response {
    if let Some(refusal) = refusal(response.status()) {
        refusal.count();
    }
    response
}

#[cfg(test)]
impl Refusal {
    /// How often this has been counted in this process, by any test.
    pub(crate) fn counted(self) -> u64 {
        ALL.iter()
            .zip(&COUNTS.0)
            .find(|(each, _)| **each == self)
            .map_or(0, |(_, count)| count.load(Ordering::Relaxed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_series_is_there_from_zero_and_each_metric_is_typed_once() {
        let counts = Counts::new();
        let before = counts.render();
        assert_eq!(
            before.lines().filter(|line| line.ends_with(" 0")).count(),
            ALL.len()
        );
        for metric in [
            "workforce_http_refused",
            "workforce_sign_in_failed",
            "workforce_webhook_refused",
            "workforce_pairing_refused",
            "workforce_limit_lockouts",
        ] {
            let typed = format!("# TYPE {metric} counter");
            assert_eq!(before.matches(&typed).count(), 1, "{metric}");
        }
    }

    #[test]
    fn each_refusal_moves_only_its_own_series() {
        for refusal in ALL {
            let (metric, labels) = refusal.series();
            let counts = Counts::new();
            counts.add(refusal);
            counts.add(refusal);
            let rendered = counts.render();
            let moved: Vec<&str> = rendered
                .lines()
                .filter(|line| !line.starts_with('#') && !line.ends_with(" 0"))
                .collect();
            assert_eq!(moved.len(), 1, "{rendered}");
            assert_eq!(moved[0], format!("{metric}{labels} 2"));
        }
    }

    #[tokio::test]
    async fn only_refused_responses_are_counted() {
        use axum::routing::get;
        use tower::ServiceExt;

        let routes = axum::Router::new()
            .route("/ok", get(|| async { StatusCode::OK }))
            .route("/who", get(|| async { StatusCode::UNAUTHORIZED }))
            .route("/slow", get(|| async { StatusCode::TOO_MANY_REQUESTS }))
            .layer(axum::middleware::from_fn(count_refused));
        for (path, refusal) in [
            ("/who", Refusal::Unauthorized),
            ("/slow", Refusal::RateLimited),
        ] {
            let before = refusal.counted();
            for path in ["/ok", path] {
                let request = Request::get(path).body(axum::body::Body::empty()).unwrap();
                routes.clone().oneshot(request).await.unwrap();
            }
            assert!(refusal.counted() > before, "{path}");
        }
        assert_eq!(Refusal::of(StatusCode::OK), None);
        assert_eq!(Refusal::of(StatusCode::NOT_FOUND), None);
        assert_eq!(
            [
                StatusCode::OK,
                StatusCode::UNAUTHORIZED,
                StatusCode::NOT_FOUND,
                StatusCode::TOO_MANY_REQUESTS,
            ]
            .map(Refusal::of_pairing),
            [
                None,
                None,
                Some(Refusal::PairingNotFound),
                Some(Refusal::PairingLimited),
            ]
        );
    }
}
