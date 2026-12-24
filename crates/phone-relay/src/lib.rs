//! The relay between a phone and the person's own computer. Both dial out to
//! it, so nothing on the computer listens to the internet. It moves their
//! encrypted messages, which it can't read, and keeps none of them.
//!
//! What each end says to it is [`workforce_phone_link::envelope`]. A computer
//! proves which room is its own and says whose passes open it; a phone comes
//! with a pass.
//!
//! **More than one copy.** A computer and its phone may land on different
//! copies. Postgres says which copy each computer is connected to (`store`):
//! that copy leases the room and renews it, and each connection has an epoch.
//! The newest epoch wins: an older connection is closed at its copy's next
//! renewal, and whatever it still asks of Postgres is refused at once. A copy
//! that can't renew closes its rooms before their leases run out. A phone is
//! carried on to its computer's copy over a socket between the two
//! (`copies`).
//!
//! **No connection makes this grow without bound.** Each queue has a length,
//! each write a time limit, and each phone a speed, as do the attempts and the
//! sockets of each address. A phone's messages wait in its own queue, which
//! holds as much as a computer may send it unasked. A client that never
//! finishes asking for a socket isn't counted: the proxy in front gives up on
//! those.

mod address;
mod computer;
mod connection;
mod copies;
mod limits;
mod phone;
mod room;
mod store;
#[cfg(feature = "test-support")]
pub mod testing;
mod wire;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::serve::ListenerExt;
use axum::Router;
use eyre::Context;
use futures::{Sink, Stream};
use socket2::SockRef;
use tokio::net::TcpListener;
use tokio::time::{interval, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::level_filters::LevelFilter;
use tracing::Subscriber;
use tracing_subscriber::filter::{filter_fn, EnvFilter, FilterExt};
use tracing_subscriber::layer::Filter;
use tracing_subscriber::registry::LookupSpan;
use workforce_client_address::TrustedProxyConfig;
use workforce_phone_link::envelope::{Reason, RelayAddress, COMPUTER_PATH, PHONE_PATH};
use workforce_phone_link::{RoomId, MAX_MESSAGE};

use address::{overlooked, Client};
pub use copies::Copy;
use limits::{Asks, Attempts, Doors, Entered, Seldom, Subject};
use room::Rooms;
use store::Holding;
pub use store::Store;
use wire::Wire;

/// The largest message any socket takes: the largest encrypted one with room
/// to spare, so that one a little too large is still answered with why.
const MAX_SOCKET_MESSAGE: usize = 2 * MAX_MESSAGE;
const SOCKET_BUFFER: usize = 16 * 1024;
/// What the system may hold for a socket each way; Linux doubles it. Left to
/// itself, Linux holds 4 MB for whoever stops reading, which counts against
/// the relay's memory. This slows a socket whose other end is far away, but
/// what connects here is a proxy or another copy, both near.
const SYSTEM_BUFFER: usize = 16 * 1024;

/// How this copy of the relay runs.
#[derive(Clone)]
pub struct Settings {
    /// Where computers and phones reach the relay: every copy has the same.
    pub address: RelayAddress,
    /// The proxies whose word is taken for where a connection came from. With
    /// none, the address that connected is the client, whatever it says.
    pub proxies: TrustedProxyConfig,
    /// None when this is the only copy.
    pub copy: Option<Copy>,
    pub limits: Limits,
    pub timing: Timing,
}

#[derive(Debug, Clone)]
pub struct Limits {
    /// Of one phone, each way.
    pub bytes_per_second: u32,
    /// Connected to one computer at once.
    pub phones: usize,
    /// Paired with one computer.
    pub phone_passes: u32,
    /// Codes one computer may have waiting to be scanned.
    pub offer_passes: u32,
    /// Connections one address may try a minute, on all copies together.
    pub attempts_per_address: u32,
    /// Computers never seen before that one address may bring an hour. In a
    /// day it may bring five times as many.
    pub rooms_per_address: u32,
    /// Connections one computer may try a minute, on all copies together.
    pub attempts_per_computer: u32,
    /// Connections one phone may try a minute.
    pub attempts_per_phone: u32,
    /// Connections one computer's phones may try a minute between them.
    pub attempts_per_room: u32,
    /// Passes one computer may register or remove at once. After those it may
    /// one a second.
    pub asks_at_once: u32,
    /// Open on this copy at once. A fifth of them is kept for computers that
    /// phones have come to, and those phones. The memory a copy needs is a
    /// multiple of this: end-user-docs/configuration/phone-relay.mdx says how
    /// much.
    pub sockets: usize,
    /// Open on this copy at once from one address.
    pub sockets_per_address: u32,
    /// Open on this copy at once from what hasn't yet proved to be another
    /// copy.
    pub copies_arriving: usize,
    /// Of those, from one address.
    pub copies_arriving_per_address: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes_per_second: 1024 * 1024,
            phones: 8,
            phone_passes: 64,
            offer_passes: 8,
            attempts_per_address: 120,
            rooms_per_address: 100,
            attempts_per_computer: 30,
            attempts_per_phone: 30,
            attempts_per_room: 120,
            asks_at_once: 80,
            sockets: 1_000,
            sockets_per_address: 128,
            copies_arriving: 256,
            copies_arriving_per_address: 64,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Timing {
    pub lease: Duration,
    pub renew_every: Duration,
    /// How long before its lease runs out a room that wasn't renewed is
    /// closed.
    pub lease_margin: Duration,
    pub offer_lasts: Duration,
    /// For a computer without a phone to have no pass one could come with.
    pub unused_within: Duration,
    pub sweep_every: Duration,
    /// For the other end to say who it is, and for a copy to answer.
    pub answer_within: Duration,
    pub ping_every: Duration,
    pub quiet_within: Duration,
    pub write_within: Duration,
    /// For the other end to read why its socket is closed.
    pub linger: Duration,
    /// For every socket to be closed when this copy stops.
    pub stop_within: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            lease: Duration::from_secs(30),
            renew_every: Duration::from_secs(10),
            lease_margin: Duration::from_secs(3),
            offer_lasts: Duration::from_secs(2 * 60),
            unused_within: Duration::from_secs(5 * 60),
            sweep_every: Duration::from_secs(60),
            answer_within: Duration::from_secs(10),
            ping_every: Duration::from_secs(20),
            quiet_within: Duration::from_secs(60),
            write_within: Duration::from_secs(10),
            linger: Duration::from_secs(2),
            stop_within: Duration::from_secs(20),
        }
    }
}

/// One running copy of the relay.
pub(crate) struct Relay {
    settings: Settings,
    store: Store,
    /// What Postgres knows this copy by: where the others dial it, or a name
    /// of its own when there are none.
    name: String,
    rooms: Rooms,
    doors: Arc<Doors>,
    attempts: Attempts,
    asks: Asks,
    /// The sockets on the copies' listener that haven't proved to be one's.
    arriving: Arc<Doors>,
    bad_proofs: Seldom,
    healthy: AtomicBool,
    stopping: CancellationToken,
    sockets: TaskTracker,
}

/// Serves computers and phones on `public`, and the other copies on `copies`,
/// until `stop`. Then it takes no more connections, tells every socket that it
/// is stopping, and returns once they are closed.
pub async fn run(
    settings: Settings,
    store: Store,
    public: TcpListener,
    copies: Option<TcpListener>,
    stop: CancellationToken,
) -> eyre::Result<()> {
    let limits = &settings.limits;
    let copy = settings.copy.as_ref();
    let relay = Arc::new(Relay {
        name: copy.map_or_else(
            || uuid::Uuid::new_v4().to_string(),
            |copy| copy.address.clone(),
        ),
        doors: Arc::new(Doors::new(limits.sockets, limits.sockets_per_address)),
        attempts: Attempts::new(copy.map_or_else(computer::nonce, Copy::attempts_key)),
        asks: Asks::new(limits.asks_at_once),
        arriving: Arc::new(Doors::new(
            limits.copies_arriving,
            limits.copies_arriving_per_address,
        )),
        bad_proofs: Seldom::default(),
        rooms: Rooms::default(),
        healthy: AtomicBool::new(true),
        stopping: stop.clone(),
        sockets: TaskTracker::new(),
        settings,
        store,
    });
    let public_routes = Router::new()
        .route(COMPUTER_PATH, get(computer_socket))
        .route(PHONE_PATH, get(phone_socket))
        .route("/health", get(health));
    let copy_routes = Router::new().route(copies::COPY_PATH, get(copy_socket));

    let served = async {
        tokio::try_join!(serve(&relay, public, public_routes), async {
            match copies {
                Some(copies) => serve(&relay, copies, copy_routes).await,
                None => Ok(()),
            }
        })?;
        relay.sockets.close();
        relay.sockets.wait().await;
        eyre::Ok(())
    };
    let stopped_late = async {
        stop.cancelled().await;
        tokio::time::sleep(relay.settings.timing.stop_within).await;
    };
    tokio::select! {
        served = served => served,
        () = stopped_late => {
            tracing::warn!("some sockets were still open when the relay stopped");
            Ok(())
        }
        () = keep_leases(&relay) => Ok(()),
        () = keep_tidy(&relay) => Ok(()),
    }
}

async fn serve(
    relay: &Arc<Relay>,
    listener: TcpListener,
    routes: Router<Arc<Relay>>,
) -> eyre::Result<()> {
    // Every socket it accepts gets the same.
    bound_buffers(&listener).context("limiting what the system holds for each socket")?;
    let listener = listener.tap_io(|stream| {
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!(%error, "a socket kept its delay");
        }
    });
    let routes = routes
        .with_state(Arc::clone(relay))
        .into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, routes)
        .with_graceful_shutdown(relay.stopping.clone().cancelled_owned())
        .await
        .context("serving the relay")
}

async fn computer_socket(
    State(relay): State<Arc<Relay>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    relay.enter(peer, &headers, upgrade, computer::serve).await
}

async fn phone_socket(
    State(relay): State<Arc<Relay>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    relay.enter(peer, &headers, upgrade, phone::serve).await
}

async fn copy_socket(
    State(relay): State<Arc<Relay>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    upgrade: WebSocketUpgrade,
) -> Response {
    match relay.arriving.enter(Client::at(peer.ip().to_canonical())) {
        Some(arrival) => relay.upgrade(upgrade, |relay, socket| {
            copies::serve(relay, socket, arrival)
        }),
        None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn health(State(relay): State<Arc<Relay>>) -> StatusCode {
    match relay.healthy.load(Ordering::Relaxed) && !relay.stopping.is_cancelled() {
        true => StatusCode::OK,
        false => StatusCode::SERVICE_UNAVAILABLE,
    }
}

impl Relay {
    /// Upgrades a connection from outside, within what its address may open
    /// and try.
    async fn enter<F, S>(
        self: Arc<Self>,
        peer: SocketAddr,
        headers: &HeaderMap,
        upgrade: WebSocketUpgrade,
        serve: S,
    ) -> Response
    where
        S: FnOnce(Arc<Self>, WebSocket, Entered) -> F + Send + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        let proxies = &self.settings.proxies;
        if overlooked(proxies, peer.ip(), headers) {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                tracing::warn!("connections come through a proxy that isn't among the trusted ones, so all of its clients are counted as one address");
            });
        }
        let client = Client::at(proxies.client_ip(Some(peer), headers));
        let limits = client.limits(self.settings.limits.attempts_per_address);
        let tried: Vec<_> = limits
            .map(|(network, most)| (Subject::Network(network), most))
            .collect();
        let Some(entered) = self.doors.enter(client) else {
            return (StatusCode::TOO_MANY_REQUESTS, "too many open sockets").into_response();
        };
        match self.attempt(tried).await {
            Ok(()) => self.upgrade(upgrade, move |relay, socket| serve(relay, socket, entered)),
            Err(Reason::TooMany) => {
                (StatusCode::TOO_MANY_REQUESTS, "too many attempts").into_response()
            }
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }

    fn upgrade<F, S>(self: Arc<Self>, upgrade: WebSocketUpgrade, serve: S) -> Response
    where
        S: FnOnce(Arc<Self>, WebSocket) -> F + Send + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        let sockets = self.sockets.clone();
        let config = socket_config();
        upgrade
            .read_buffer_size(config.read_buffer_size)
            .write_buffer_size(config.write_buffer_size)
            .max_write_buffer_size(config.max_write_buffer_size)
            .max_message_size(MAX_SOCKET_MESSAGE)
            .max_frame_size(MAX_SOCKET_MESSAGE)
            .on_upgrade(move |socket| sockets.track_future(serve(self, socket)))
    }

    async fn attempt(
        &self,
        subjects: impl IntoIterator<Item = (Subject, u32)>,
    ) -> Result<(), Reason> {
        self.attempts.count(&self.store, subjects).await
    }

    fn wire<S, E>(&self, socket: S, bytes_per_second: u32) -> Wire<S>
    where
        S: Stream<Item = Result<Message, E>> + Sink<Message, Error = E> + Unpin,
    {
        Wire::new(socket, bytes_per_second, &self.settings.timing)
    }

    async fn unless_stopping<T>(
        &self,
        work: impl Future<Output = Result<T, Reason>>,
    ) -> Result<T, Reason> {
        tokio::select! {
            done = work => done,
            () = self.stopping.cancelled() => Err(Reason::Restarting),
        }
    }

    async fn in_time<T>(
        &self,
        answer: impl Future<Output = Result<T, Reason>>,
    ) -> Result<T, Reason> {
        tokio::time::timeout(self.settings.timing.answer_within, answer)
            .await
            .unwrap_or(Err(Reason::Quiet))
    }
}

fn bound_buffers<'s>(socket: impl Into<SockRef<'s>>) -> std::io::Result<()> {
    let socket = socket.into();
    socket.set_send_buffer_size(SYSTEM_BUFFER)?;
    socket.set_recv_buffer_size(SYSTEM_BUFFER)
}

fn socket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(SOCKET_BUFFER)
        .write_buffer_size(0)
        .max_write_buffer_size(2 * MAX_SOCKET_MESSAGE)
        .max_message_size(Some(MAX_SOCKET_MESSAGE))
        .max_frame_size(Some(MAX_SOCKET_MESSAGE))
}

/// Renews this copy's leases, and ends the rooms that another connection has
/// taken or that are of no use.
async fn keep_leases(relay: &Relay) {
    let timing = &relay.settings.timing;
    let mut renewals = interval(timing.renew_every);
    renewals.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        renewals.tick().await;
        let asked = Instant::now();
        let rooms = relay.rooms.all();
        let held: Vec<Holding> = rooms.iter().map(|room| room.holding).collect();
        let renewed = relay.store.renew(&held, timing.lease).await;
        relay.healthy.store(renewed.is_ok(), Ordering::Relaxed);
        for room in rooms {
            let Ok(renewed) = &renewed else { break };
            let Some(opens) = renewed.get(&room.holding.room) else {
                room.end(Reason::Replaced);
                continue;
            };
            room.leased(asked);
            if room.unused(*opens) >= timing.unused_within {
                room.end(Reason::Unused);
            }
        }
    }
}

async fn keep_tidy(relay: &Relay) {
    let mut sweeps = interval(relay.settings.timing.sweep_every);
    sweeps.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        sweeps.tick().await;
        relay.asks.forget_the_rested();
        relay.store.sweep().await;
    }
}

/// `filter`, but with details of nothing but the relay itself: libraries can
/// log what a socket carried and what Postgres was asked.
pub fn without_contents<S>(filter: EnvFilter) -> impl Filter<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    filter.and(filter_fn(|logged| {
        *logged.level() <= LevelFilter::INFO
            || logged.target().starts_with(env!("CARGO_CRATE_NAME"))
    }))
}

/// What the log calls a room: a hash of its id, which opens and finds
/// nothing.
fn tag(room: &RoomId) -> String {
    let hash = blake3::derive_key("desk phone relay 2026-12 log", &room.0);
    blake3::Hash::from(hash).to_hex()[..16].to_string()
}
