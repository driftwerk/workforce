//! What a WebSocket handshake must get past before the hub upgrades it: the
//! most sockets one person and one client address may hold open at once
//! (`[gateway.sockets]`), the largest message each socket takes, and the
//! audit line a refused handshake leaves on `sentinel.audit`.
//!
//! The caps count this hub process's sockets: an instance behind a load
//! balancer holds each person to the cap on its own share.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::WebSocketUpgrade;
use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use parking_lot::Mutex;
use tracing::warn;
use workforce_common::settings::SocketLimitsConfig;

use crate::gateway::{authenticate_ws, GatewayState, WsCaller};

/// `ws` taking messages, and so frames, of at most `max` bytes. The frame cap
/// is the message cap: a browser or the iPhone app sends each message as one
/// frame.
pub(crate) fn bounded(ws: WebSocketUpgrade, max: usize) -> WebSocketUpgrade {
    ws.max_message_size(max).max_frame_size(max)
}

/// How long a connection may be silent before the kernel probes its peer.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(60);
/// The wait between probes of a silent peer.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// Unanswered probes before the connection is taken for dead.
const KEEPALIVE_RETRIES: u32 = 4;

/// Has the kernel probe `stream`'s peer once it falls silent, so a client
/// that vanished without closing (a laptop asleep, a phone off the network)
/// ends its socket, and gives back its place, within about two minutes.
pub fn keep_alive(stream: &mut tokio::net::TcpStream) {
    let probes = socket2::TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL)
        .with_retries(KEEPALIVE_RETRIES);
    if let Err(error) = socket2::SockRef::from(&*stream).set_tcp_keepalive(&probes) {
        warn!(%error, "could not turn on TCP keepalive for a gateway connection");
    }
}

/// Where a handshake came from, as the hub's trusted proxies say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Origin {
    /// The client's address, for the audit log.
    pub(crate) client: IpAddr,
    /// The address its sockets are counted under: an IPv6 client by its /64.
    pub(crate) key: IpAddr,
}

impl Origin {
    /// The origin of a request with `headers` and `extensions`; without the
    /// connection's address, as in a test router, every request is loopback.
    pub(crate) fn of(state: &GatewayState, headers: &HeaderMap, extensions: &Extensions) -> Self {
        let peer = extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| *addr);
        Self {
            client: state.trusted_proxies.client_ip(peer, headers),
            key: state.trusted_proxies.limit_key(peer, headers),
        }
    }
}

/// Logs a handshake on `socket` refused for `reason`, with the client's
/// address and only a [`crate::token_hint`] of the `token` it presented.
pub(crate) fn audit_refused(socket: &str, origin: Origin, reason: &str, token: &str) {
    warn!(
        target: "sentinel.audit",
        socket,
        client = %origin.client,
        reason,
        credential = %crate::token_hint::hint(token),
        "WebSocket auth failed"
    );
}

/// Authenticates a handshake on `socket` presenting `token`, and takes the
/// caller's place among the sockets open now. The refusal, logged, is what
/// the upgrade is answered with.
pub(crate) async fn admit(
    state: &GatewayState,
    socket: &str,
    origin: Origin,
    token: &str,
) -> Result<(WsCaller, SocketSlot), Response> {
    let caller = authenticate_ws(state, token).await.map_err(|refusal| {
        audit_refused(socket, origin, refusal.reason(), token);
        refusal.into_response()
    })?;
    let owner = caller
        .identity_id
        .as_deref()
        .or(caller.device_id.as_deref());
    let slot = state
        .sockets
        .place(socket, owner, origin)
        .map_err(IntoResponse::into_response)?;
    Ok((caller, slot))
}

/// Whose sockets a count is of.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Holder {
    Identity(String),
    Address(IpAddr),
}

/// The WebSockets open now on this hub process, by person and by address.
#[derive(Debug)]
pub struct SocketLimits {
    config: SocketLimitsConfig,
    open: Mutex<HashMap<Holder, usize>>,
}

impl Default for SocketLimits {
    fn default() -> Self {
        Self::new(SocketLimitsConfig::default())
    }
}

impl SocketLimits {
    pub fn new(config: SocketLimitsConfig) -> Self {
        Self {
            config,
            open: Mutex::default(),
        }
    }

    fn cap(&self, holder: &Holder) -> usize {
        match holder {
            Holder::Identity(_) => self.config.max_per_identity.get(),
            Holder::Address(_) => self.config.max_per_address.get(),
        }
    }

    /// A place for one more socket on `socket` of `identity` from `origin`,
    /// held until the [`SocketSlot`] drops; a 429, logged, when either holds
    /// as many as it may. A loopback client is counted by person alone.
    pub(crate) fn place(
        self: &Arc<Self>,
        socket: &str,
        identity: Option<&str>,
        origin: Origin,
    ) -> Result<SocketSlot, TooMany> {
        let holders: Vec<Holder> = identity
            .map(|id| Holder::Identity(id.to_owned()))
            .into_iter()
            .chain((!origin.key.is_loopback()).then_some(Holder::Address(origin.key)))
            .collect();
        let mut open = self.open.lock();
        if let Some(full) = holders
            .iter()
            .find(|holder| open.get(*holder).copied().unwrap_or(0) >= self.cap(holder))
        {
            let by = match full {
                Holder::Identity(_) => "person",
                Holder::Address(_) => "address",
            };
            warn!(
                target: "sentinel.audit",
                socket,
                client = %origin.client,
                by,
                "WebSocket refused: too many open"
            );
            return Err(TooMany);
        }
        holders
            .iter()
            .for_each(|holder| *open.entry(holder.clone()).or_default() += 1);
        Ok(SocketSlot {
            limits: Arc::clone(self),
            holders,
        })
    }

    fn release(&self, holders: &[Holder]) {
        let mut open = self.open.lock();
        for holder in holders {
            match open.get_mut(holder) {
                Some(count) if *count > 1 => *count -= 1,
                Some(_) => {
                    open.remove(holder);
                }
                None => {}
            }
        }
    }
}

/// A handshake refused for the sockets its person or address holds: a 429.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TooMany;

impl IntoResponse for TooMany {
    fn into_response(self) -> Response {
        (
            StatusCode::TOO_MANY_REQUESTS,
            axum::Json(serde_json::json!({
                "error": "too_many_sockets",
                "message": "Too many connections are open to this hub for you or your network; \
                            close some or try again shortly.",
            })),
        )
            .into_response()
    }
}

/// One open socket's place in [`SocketLimits`], given back when it drops.
#[must_use]
pub(crate) struct SocketSlot {
    limits: Arc<SocketLimits>,
    holders: Vec<Holder>,
}

impl Drop for SocketSlot {
    fn drop(&mut self) {
        self.limits.release(&self.holders);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroUsize;

    fn limits(per_identity: usize, per_address: usize) -> Arc<SocketLimits> {
        Arc::new(SocketLimits::new(SocketLimitsConfig {
            max_per_identity: NonZeroUsize::new(per_identity).unwrap(),
            max_per_address: NonZeroUsize::new(per_address).unwrap(),
        }))
    }

    fn from(address: &str) -> Origin {
        let ip = address.parse().unwrap();
        Origin {
            client: ip,
            key: ip,
        }
    }

    #[test]
    fn a_person_holds_up_to_their_cap_and_a_closed_socket_frees_its_place() {
        let limits = limits(2, 100);
        let first = limits
            .place("/ws", Some("ann"), from("203.0.113.7"))
            .unwrap();
        let _second = limits
            .place("/ws", Some("ann"), from("198.51.100.9"))
            .unwrap();
        let refused = limits
            .place("/ws", Some("ann"), from("192.0.2.1"))
            .err()
            .unwrap();
        assert_eq!(
            refused.into_response().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert!(limits.place("/ws", Some("bob"), from("192.0.2.1")).is_ok());
        drop(first);
        assert!(limits.place("/ws", Some("ann"), from("192.0.2.1")).is_ok());
    }

    #[test]
    fn an_address_holds_up_to_its_cap_whoever_connects_from_it() {
        let limits = limits(100, 2);
        let _a = limits
            .place("/ws", Some("ann"), from("203.0.113.7"))
            .unwrap();
        let _b = limits
            .place("/ws", Some("bob"), from("203.0.113.7"))
            .unwrap();
        assert!(limits
            .place("/ws", Some("cat"), from("203.0.113.7"))
            .is_err());
        assert!(limits.place("/ws", None, from("203.0.113.7")).is_err());
        assert!(limits
            .place("/ws", Some("cat"), from("203.0.113.8"))
            .is_ok());
    }

    #[test]
    fn a_refused_socket_takes_no_place() {
        let limits = limits(1, 1);
        let _held = limits
            .place("/ws", Some("ann"), from("203.0.113.7"))
            .unwrap();
        assert!(limits
            .place("/ws", Some("bob"), from("203.0.113.7"))
            .is_err());
        assert!(limits
            .place("/ws", Some("bob"), from("198.51.100.9"))
            .is_ok());
    }

    #[test]
    fn loopback_is_counted_by_person_alone() {
        let limits = limits(3, 1);
        let held: Vec<_> = ["127.0.0.1", "::1", "127.0.0.1"]
            .into_iter()
            .map(|address| limits.place("/ws", Some("ann"), from(address)).unwrap())
            .collect();
        assert!(limits.place("/ws", Some("ann"), from("127.0.0.1")).is_err());
        assert!(limits.place("/ws", Some("bob"), from("127.0.0.1")).is_ok());
        drop(held);
    }

    #[tokio::test]
    async fn a_gateway_connection_has_its_silent_peer_probed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap());
        let (accepted, _client) = tokio::join!(listener.accept(), client);
        let (mut stream, _) = accepted.unwrap();
        keep_alive(&mut stream);
        let socket = socket2::SockRef::from(&stream);
        assert!(socket.keepalive().unwrap());
        assert_eq!(socket.keepalive_time().unwrap(), KEEPALIVE_IDLE);
    }

    #[test]
    fn every_place_given_back_leaves_nothing_counted() {
        let limits = limits(4, 4);
        let held: Vec<_> = (0..4)
            .map(|_| {
                limits
                    .place("/ws", Some("ann"), from("203.0.113.7"))
                    .unwrap()
            })
            .chain([limits.place("/ws", None, from("198.51.100.9")).unwrap()])
            .collect();
        assert_eq!(limits.open.lock().len(), 3);
        drop(held);
        assert!(limits.open.lock().is_empty());
    }
}
