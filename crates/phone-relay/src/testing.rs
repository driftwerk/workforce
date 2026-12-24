//! Copies of the relay for a test to run, stop and kill.

use std::net::SocketAddr;

use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;
use workforce_client_address::TrustedProxyConfig;
use workforce_postgres::PostgresConfig;

use crate::{run, Copy, Limits, Settings, Store, Timing};

pub const ADDRESS: &str = "https://relay.example.com";
pub const SECRET: &str = "a key that only the copies of one relay share";

/// How a copy is run, when not as usual.
pub struct Setup {
    pub limits: Limits,
    pub timing: Timing,
    pub proxies: &'static [&'static str],
    /// The secret it shares with other copies, when there are any.
    pub secret: Option<&'static str>,
    /// Where others are told to dial it, when that isn't where it listens.
    pub dialed_at: Option<String>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            timing: Timing::default(),
            proxies: &[],
            secret: Some(SECRET),
            dialed_at: None,
        }
    }
}

/// A copy of the relay on a runtime and a pool of its own, so it can be killed
/// as a process is: at once, saying nothing.
pub struct Running {
    pub public: SocketAddr,
    pub copies: SocketAddr,
    pub stop: CancellationToken,
    pub stopped: Option<tokio::sync::oneshot::Receiver<()>>,
    pub runtime: Option<Runtime>,
}

impl Running {
    pub async fn start(config: &PostgresConfig, limits: Limits, timing: Timing) -> Self {
        let setup = Setup {
            limits,
            timing,
            ..Setup::default()
        };
        Self::set_up(config, setup).await
    }

    pub async fn set_up(config: &PostgresConfig, setup: Setup) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let stop = CancellationToken::new();
        let (config, stopping) = (config.clone(), stop.clone());
        let (listening, listens) = tokio::sync::oneshot::channel();
        let (done, stopped) = tokio::sync::oneshot::channel();
        runtime.spawn(async move {
            let store = Store::open(&config).await.unwrap();
            let public = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let copies = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let copies_at = copies.local_addr().unwrap();
            let dialed_at = setup.dialed_at.unwrap_or(copies_at.to_string());
            let proxies = setup.proxies.iter().map(|proxy| proxy.parse().unwrap());
            let settings = Settings {
                address: ADDRESS.parse().unwrap(),
                proxies: TrustedProxyConfig::new(proxies.collect(), None).unwrap(),
                copy: setup
                    .secret
                    .map(|secret| Copy::new(dialed_at, secret).unwrap()),
                limits: setup.limits,
                timing: setup.timing,
            };
            let copies = settings.copy.is_some().then_some(copies);
            let public_at = public.local_addr().unwrap();
            listening.send((public_at, copies_at)).unwrap();
            run(settings, store, public, copies, stopping)
                .await
                .unwrap();
            let _ = done.send(());
        });
        let (public, copies) = listens.await.unwrap();
        Self {
            public,
            copies,
            stop,
            stopped: Some(stopped),
            runtime: Some(runtime),
        }
    }

    pub async fn usual(config: &PostgresConfig) -> Self {
        Self::start(config, Limits::default(), Timing::default()).await
    }

    pub fn url(&self, path: &str) -> String {
        format!("ws://{}{path}", self.public)
    }

    pub fn kill(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }

    pub async fn health(&self) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut socket = TcpStream::connect(self.public).await.unwrap();
        socket
            .write_all(b"GET /health HTTP/1.1\r\nhost: relay\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        socket.read_to_string(&mut answer).await.unwrap();
        answer.split(' ').nth(1).unwrap().parse().unwrap()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.kill();
    }
}
