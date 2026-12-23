//! Signing in to Slack on a person's own Slack app ([`crate::desk_connections::app`]).
//! Slack sends a sign-in back only to an `https` address, never to a
//! computer's loopback, so Desk's Slack app names this hub's forwarding
//! page, reached over `https`: it sends the person's browser on to the
//! loopback port after it, where their own hub completes the sign-in. The
//! code it carries is worth nothing without the app's secret, which only
//! that hub keeps, and the sign-in's `state` is checked there.

use axum::extract::{Path, Query, RawQuery};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

/// The hub route a Slack sign-in completes on.
pub const CALLBACK: &str = "/api/auth/slack/callback";

/// The lowest port a forwarded sign-in is sent on to: never a system one.
const LOWEST_PORT: u16 = 1024;

/// Where a sign-in Slack sent to the forwarding page goes on to: this
/// computer's loopback `port`, with Slack's own query as it came. `None`
/// for a port that isn't one.
pub fn forwarded(port: &str, query: Option<&str>) -> Option<String> {
    let port: u16 = port.parse().ok().filter(|p| *p >= LOWEST_PORT)?;
    let query = query.map_or(String::new(), |q| format!("?{q}"));
    Some(format!("http://127.0.0.1:{port}{CALLBACK}{query}"))
}

/// `GET /api/auth/slack/forward/{port}`: the person's browser, sent on to
/// their own hub's callback on `port`.
pub async fn forward(Path(port): Path<String>, RawQuery(query): RawQuery) -> Response {
    match forwarded(&port, query.as_deref()) {
        Some(to) => (
            StatusCode::FOUND,
            [
                (header::LOCATION, to),
                (header::CACHE_CONTROL, "no-store".to_string()),
                (header::REFERRER_POLICY, "no-referrer".to_string()),
            ],
        )
            .into_response(),
        None => (
            StatusCode::BAD_REQUEST,
            "This isn't a Desk sign-in address.",
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct CallbackParams {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// `GET /api/auth/slack/callback`: completes a Slack sign-in Desk's
/// Connections started on this hub.
pub async fn callback(Query(params): Query<CallbackParams>) -> Response {
    const UNKNOWN: &str =
        "This Slack sign-in isn't one this hub started, or it has expired. Start it again from Desk.";
    #[cfg(feature = "postgres")]
    {
        let code = params.code.as_deref().filter(|_| params.error.is_none());
        crate::desk_connections::app::callback(params.state.as_deref(), code)
            .await
            .unwrap_or_else(|| crate::desk_connections::app::page(false, UNKNOWN))
    }
    #[cfg(not(feature = "postgres"))]
    {
        let _ = params;
        (StatusCode::NOT_FOUND, UNKNOWN).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sign_in_goes_on_to_the_loopback_port_with_slacks_query() {
        assert_eq!(
            forwarded("50148", Some("code=c1&state=s1")).as_deref(),
            Some("http://127.0.0.1:50148/api/auth/slack/callback?code=c1&state=s1")
        );
        assert_eq!(
            forwarded("50148", None).as_deref(),
            Some("http://127.0.0.1:50148/api/auth/slack/callback")
        );
    }

    #[test]
    fn only_a_users_port_is_forwarded_to() {
        for port in ["80", "0", "65536", "50148@evil.example", "", "-1"] {
            assert_eq!(forwarded(port, Some("code=c")), None, "{port}");
        }
    }
}
