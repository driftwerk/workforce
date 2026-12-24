use std::net::SocketAddr;

use clap::Parser;
use eyre::Context;
use ipnetwork::IpNetwork;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};
use workforce_client_address::TrustedProxyConfig;
use workforce_phone_link::envelope::RelayAddress;
use workforce_phone_relay::{run, without_contents, Copy, Limits, Settings, Store, Timing};
use workforce_postgres::{PostgresConfig, SslMode};

/// The relay that lets a phone reach the person's own computer from anywhere.
///
/// It serves plain HTTP: put a proxy that holds the certificate in front of
/// it. Every option can be given in the environment instead, which keeps the
/// secret ones out of the process list.
#[derive(Parser)]
#[command(name = "workforce-phone-relay", version)]
struct Args {
    /// Where computers and phones reach the relay, e.g.
    /// https://relay.example.com. Each computer signs the address it dialed, so
    /// this must be exactly the one set in Desk.
    #[arg(long, env = "PHONE_RELAY_ADDRESS")]
    address: RelayAddress,

    /// What to listen on for computers, phones and health checks.
    #[arg(long, env = "PHONE_RELAY_LISTEN", default_value = "0.0.0.0:8080")]
    listen: SocketAddr,

    /// The Postgres database, as postgres://user:password@host:port/name.
    #[arg(long, env = "PHONE_RELAY_POSTGRES_URL", hide_env_values = true)]
    postgres_url: String,

    /// Encrypt the connection to Postgres, without checking its certificate.
    #[arg(long, env = "PHONE_RELAY_POSTGRES_TLS")]
    postgres_tls: bool,

    /// The most connections to Postgres this copy opens, besides one that only
    /// renews leases.
    #[arg(long, env = "PHONE_RELAY_POSTGRES_POOL", default_value_t = 16, value_parser = clap::value_parser!(u16).range(2..))]
    postgres_pool: u16,

    /// The proxies in front of the relay, as addresses or networks separated by
    /// commas, e.g. 10.0.0.0/8. Limits are counted by client address. By
    /// default no header is believed and the client is whatever address
    /// connects, which behind a proxy is the proxy itself, so everyone would
    /// share one count. The X-Forwarded-For of the proxies named here is
    /// believed, up to the last address that isn't one of them. Never name a
    /// network that clients can connect from directly.
    #[arg(long, env = "PHONE_RELAY_TRUSTED_PROXIES", value_delimiter = ',')]
    trusted_proxies: Vec<IpNetwork>,

    /// With more than one copy: what to listen on for the other copies. Keep it
    /// on a private network.
    #[arg(long, env = "PHONE_RELAY_COPY_LISTEN", requires_all = ["copy_address", "copy_key"])]
    copy_listen: Option<SocketAddr>,

    /// With more than one copy: the host and port the others reach this one's
    /// copy listener at. Each copy has its own.
    #[arg(long, env = "PHONE_RELAY_COPY_ADDRESS", requires_all = ["copy_listen", "copy_key"])]
    copy_address: Option<String>,

    /// With more than one copy: a secret of at least 32 characters, the same
    /// for all, that they know each other by.
    #[arg(long, env = "PHONE_RELAY_COPY_KEY", hide_env_values = true, requires_all = ["copy_listen", "copy_address"])]
    copy_key: Option<String>,

    /// Connections one address may try a minute, on all copies together.
    #[arg(long, env = "PHONE_RELAY_ATTEMPTS_PER_ADDRESS", default_value_t = Limits::default().attempts_per_address)]
    attempts_per_address: u32,

    /// Computers never seen before that one address may bring an hour. In
    /// a day it may bring five times as many.
    #[arg(long, env = "PHONE_RELAY_ROOMS_PER_ADDRESS", default_value_t = Limits::default().rooms_per_address)]
    rooms_per_address: u32,

    /// Connections this copy holds open at once. The memory it needs grows with
    /// them. With several copies each can take three open files, and the
    /// system's limit on those has to be higher.
    #[arg(long, env = "PHONE_RELAY_SOCKETS", default_value_t = Limits::default().sockets)]
    sockets: usize,

    /// Connections this copy holds open at once from one address.
    #[arg(long, env = "PHONE_RELAY_SOCKETS_PER_ADDRESS", default_value_t = Limits::default().sockets_per_address)]
    sockets_per_address: u32,
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(without_contents(filter)))
        .init();

    let args = Args::parse();
    let postgres = PostgresConfig {
        enabled: true,
        url: Some(args.postgres_url),
        pool_size: args.postgres_pool.into(),
        application_name: Some("workforce-phone-relay".into()),
        sslmode: match args.postgres_tls {
            true => SslMode::Require,
            false => SslMode::Disable,
        },
        ..PostgresConfig::default()
    };
    let settings = Settings {
        address: args.address,
        proxies: TrustedProxyConfig::new(args.trusted_proxies, None)
            .context("PHONE_RELAY_TRUSTED_PROXIES")?,
        copy: args
            .copy_address
            .zip(args.copy_key)
            .map(|(address, key)| Copy::new(address, &key))
            .transpose()?,
        limits: Limits {
            attempts_per_address: args.attempts_per_address,
            rooms_per_address: args.rooms_per_address,
            sockets: args.sockets,
            sockets_per_address: args.sockets_per_address,
            ..Limits::default()
        },
        timing: Timing::default(),
    };
    let store = Store::open(&postgres)
        .await
        .context("opening the relay's database")?;
    let public = listen(args.listen).await?;
    let copies = match args.copy_listen {
        Some(address) => Some(listen(address).await?),
        None => None,
    };
    let stop = CancellationToken::new();
    let _signals =
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(stop_on_signal(stop.clone())));
    tracing::info!(address = %settings.address, listen = %args.listen, "the relay is ready");
    run(settings, store, public, copies, stop).await
}

async fn listen(address: SocketAddr) -> eyre::Result<TcpListener> {
    TcpListener::bind(address)
        .await
        .with_context(|| format!("listening on {address}"))
}

async fn stop_on_signal(stop: CancellationToken) {
    #[cfg(unix)]
    {
        let mut terminated =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminated.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await.ok();
    }
    tracing::info!("the relay is stopping");
    stop.cancel();
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    const ALONE: [&str; 5] = [
        "relay",
        "--address=https://relay.example.com",
        "--postgres-url=postgres://relay@db.example.com/relay",
        "--trusted-proxies=10.0.0.0/8,192.0.2.7",
        "--postgres-tls",
    ];

    #[test]
    fn the_options_hold_together() {
        Args::command().debug_assert();
        let args = Args::try_parse_from(ALONE).ok().unwrap();
        assert_eq!(args.trusted_proxies.len(), 2);
        assert!(args.postgres_tls && args.copy_address.is_none());
        assert!(Args::try_parse_from(&ALONE[..1]).is_err());
    }

    #[test]
    fn what_copies_need_is_given_together() {
        let copy = [
            "--copy-listen=0.0.0.0:8081",
            "--copy-address=10.0.0.5:8081",
            "--copy-key=................................",
        ];
        let with =
            |more: &[&'static str]| Args::try_parse_from(ALONE.iter().chain(more)).map(|_| ());
        assert!(with(&copy).is_ok());
        for only in copy {
            assert!(with(&[only]).is_err(), "{only}");
        }
    }
}
