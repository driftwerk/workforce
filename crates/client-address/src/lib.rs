//! The real client address of a request that came through reverse proxies (Caddy, a
//! cloud load balancer, a CDN).
//!
//! Forwarded addresses are believed only when the direct peer is one of the
//! configured trusted networks. A proxy chain appends to
//! `X-Forwarded-For`, so its leftmost entries are whatever the client sent;
//! the header is therefore read right to left and the first hop that is not a
//! trusted proxy is the client. A client address header (e.g.
//! `CF-Connecting-IP`), when configured, is read before `X-Forwarded-For`.
//! A forwarded loopback or unspecified address is never believed, since a
//! limiter may exempt loopback.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ops::ControlFlow;

use http::{HeaderMap, HeaderName};
use ipnetwork::IpNetwork;

/// A network that can't be trusted to say who the client is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BadNetwork {
    #[error("{0} trusts every peer's forwarded address, so any client could choose its own")]
    Everyone(IpNetwork),
    #[error("{0} is an IPv4 address written as IPv6: write it as IPv4, the way a peer's is read")]
    Mapped(IpNetwork),
}

/// Whether every one of `networks` can be trusted as proxies.
pub fn check(networks: &[IpNetwork]) -> Result<(), BadNetwork> {
    networks.iter().try_for_each(|network| match network {
        all if all.prefix() == 0 => Err(BadNetwork::Everyone(*all)),
        IpNetwork::V6(v6) if v6.prefix() >= 96 && v6.ip().to_ipv4_mapped().is_some() => {
            Err(BadNetwork::Mapped(*network))
        }
        _ => Ok(()),
    })
}

/// Which peers may say who the client is, and how they say it.
#[derive(Debug, Clone, Default)]
pub struct TrustedProxyConfig {
    trusted_networks: Vec<IpNetwork>,
    client_address_header: Option<HeaderName>,
}

impl TrustedProxyConfig {
    pub fn new(
        trusted_networks: Vec<IpNetwork>,
        client_address_header: Option<HeaderName>,
    ) -> Result<Self, BadNetwork> {
        check(&trusted_networks)?;
        Ok(Self {
            trusted_networks,
            client_address_header,
        })
    }

    pub fn is_trusted(&self, ip: IpAddr) -> bool {
        self.trusted_networks.iter().any(|net| net.contains(ip))
    }

    /// The address the per-client limits key on: the client behind `peer`,
    /// with an IPv6 client widened to its /64, which one client holds whole.
    pub fn limit_key(&self, peer: Option<SocketAddr>, headers: &HeaderMap) -> IpAddr {
        match self.client_ip(peer, headers) {
            IpAddr::V6(ip) if !ip.is_loopback() => {
                IpAddr::V6(Ipv6Addr::from(u128::from(ip) & (u128::MAX << 64)))
            }
            ip => ip,
        }
    }

    /// The client behind `peer`, the socket the request arrived on.
    ///
    /// An untrusted peer is the client, whatever its headers say. A trusted
    /// peer's `client_address_header` is taken when it holds one address;
    /// otherwise `X-Forwarded-For` is walked right to left past trusted hops.
    /// A hop that is not an address ends the walk at the nearest hop already
    /// vouched for, and a chain of trusted hops only resolves to its leftmost.
    /// Without a peer every request shares the loopback address.
    pub fn client_ip(&self, peer: Option<SocketAddr>, headers: &HeaderMap) -> IpAddr {
        let peer = peer.map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |peer| {
            peer.ip().to_canonical()
        });
        if !self.is_trusted(peer) {
            return peer;
        }
        self.client_address_header
            .as_ref()
            .and_then(|name| single_address(headers, name))
            .unwrap_or_else(|| self.forwarded_client(headers, peer))
    }

    fn forwarded_client(&self, headers: &HeaderMap, peer: IpAddr) -> IpAddr {
        let walk = headers
            .get_all("x-forwarded-for")
            .iter()
            .rev()
            .flat_map(|line| match line.to_str() {
                Ok(line) => line.split(',').rev().map(parse_address).collect(),
                Err(_) => vec![None],
            })
            .try_fold(peer, |nearest, hop| match hop {
                Some(ip) if self.is_trusted(ip) => ControlFlow::Continue(ip),
                Some(ip) => ControlFlow::Break(ip),
                None => ControlFlow::Break(nearest),
            });
        match walk {
            ControlFlow::Continue(ip) | ControlFlow::Break(ip) => ip,
        }
    }
}

fn single_address(headers: &HeaderMap, name: &HeaderName) -> Option<IpAddr> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (Some(value), None) => value.to_str().ok().and_then(parse_address),
        _ => None,
    }
}

fn parse_address(raw: &str) -> Option<IpAddr> {
    let raw = raw.trim();
    raw.parse::<IpAddr>()
        .or_else(|_| raw.parse::<SocketAddr>().map(|addr| addr.ip()))
        .ok()
        .map(|ip| ip.to_canonical())
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(proxies: &[&str], header: Option<&str>) -> TrustedProxyConfig {
        TrustedProxyConfig::new(
            proxies.iter().map(|net| net.parse().unwrap()).collect(),
            header.map(|name| name.parse().unwrap()),
        )
        .unwrap()
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| (HeaderName::from_static(name), value.parse().unwrap()))
            .collect()
    }

    fn resolve(config: &TrustedProxyConfig, peer: &str, pairs: &[(&'static str, &str)]) -> IpAddr {
        config.client_ip(Some(SocketAddr::new(ip(peer), 4321)), &headers(pairs))
    }

    fn ip(raw: &str) -> IpAddr {
        raw.parse().unwrap()
    }

    #[test]
    fn no_trusted_proxies_means_the_peer_is_always_the_client() {
        let config = TrustedProxyConfig::default();
        let pairs = [("x-forwarded-for", "203.0.113.7")];
        assert_eq!(resolve(&config, "10.0.0.1", &pairs), ip("10.0.0.1"));
    }

    #[test]
    fn an_untrusted_peer_is_the_client_whatever_its_headers_claim() {
        let config = config(&["10.0.0.0/8"], Some("cf-connecting-ip"));
        let pairs = [
            ("x-forwarded-for", "1.2.3.4, 10.0.0.1"),
            ("cf-connecting-ip", "5.6.7.8"),
        ];
        assert_eq!(resolve(&config, "198.51.100.5", &pairs), ip("198.51.100.5"));
    }

    #[test]
    fn a_forged_leftmost_hop_loses_to_the_address_the_proxy_appended() {
        let config = config(&["172.31.0.0/16"], None);
        let pairs = [("x-forwarded-for", "9.9.9.9, 203.0.113.7")];
        assert_eq!(resolve(&config, "172.31.8.9", &pairs), ip("203.0.113.7"));
    }

    #[test]
    fn a_multi_hop_chain_skips_every_trusted_hop_from_the_right() {
        let config = config(&["10.0.0.0/8", "172.31.0.0/16"], None);
        let pairs = [(
            "x-forwarded-for",
            "9.9.9.9, 203.0.113.7, 172.31.2.2, 10.1.1.1",
        )];
        assert_eq!(resolve(&config, "10.0.0.5", &pairs), ip("203.0.113.7"));
    }

    #[test]
    fn repeated_forwarded_lines_are_read_as_one_list_in_order() {
        let config = config(&["172.31.0.0/16"], None);
        let pairs = [
            ("x-forwarded-for", "9.9.9.9"),
            ("x-forwarded-for", "203.0.113.7, 172.31.2.2"),
        ];
        assert_eq!(resolve(&config, "172.31.8.9", &pairs), ip("203.0.113.7"));
    }

    #[test]
    fn a_garbled_hop_ends_the_walk_at_the_nearest_vouched_for_address() {
        let config = config(&["10.0.0.0/8"], None);
        let cases = [
            ("9.9.9.9, not-an-ip", "10.0.0.5"),
            ("9.9.9.9, , 10.2.2.2", "10.2.2.2"),
            ("not-an-ip", "10.0.0.5"),
        ];
        for (xff, expected) in cases {
            let pairs = [("x-forwarded-for", xff)];
            assert_eq!(resolve(&config, "10.0.0.5", &pairs), ip(expected), "{xff}");
        }
    }

    #[test]
    fn a_chain_of_trusted_hops_resolves_to_its_leftmost() {
        let config = config(&["10.0.0.0/8"], None);
        let pairs = [("x-forwarded-for", "10.9.9.9, 10.1.1.1")];
        assert_eq!(resolve(&config, "10.0.0.5", &pairs), ip("10.9.9.9"));
        assert_eq!(resolve(&config, "10.0.0.5", &[]), ip("10.0.0.5"));
    }

    #[test]
    fn hops_with_ports_and_mapped_addresses_are_read_as_their_addresses() {
        let config = config(&["10.0.0.0/8"], None);
        let pairs = [(
            "x-forwarded-for",
            "203.0.113.7:51000, [::ffff:10.1.1.1]:443",
        )];
        assert_eq!(
            resolve(&config, "::ffff:10.0.0.5", &pairs),
            ip("203.0.113.7")
        );
        let pairs = [("x-forwarded-for", "[2001:db8::7]:51000")];
        assert_eq!(resolve(&config, "10.0.0.5", &pairs), ip("2001:db8::7"));
    }

    #[test]
    fn a_trusted_peers_client_address_header_wins_over_the_forwarded_chain() {
        let config = config(&["172.31.0.0/16"], Some("CF-Connecting-IP"));
        let pairs = [
            ("x-forwarded-for", "9.9.9.9, 203.0.113.7, 104.16.0.1"),
            ("cf-connecting-ip", " 203.0.113.7 "),
        ];
        assert_eq!(resolve(&config, "172.31.8.9", &pairs), ip("203.0.113.7"));
    }

    #[test]
    fn a_missing_repeated_or_garbled_client_address_header_falls_back_to_the_chain() {
        let config = config(&["172.31.0.0/16"], Some("cf-connecting-ip"));
        let xff = ("x-forwarded-for", "9.9.9.9, 198.51.100.5");
        let cases: [&[(&'static str, &str)]; 4] = [
            &[xff],
            &[
                xff,
                ("cf-connecting-ip", "1.1.1.1"),
                ("cf-connecting-ip", "2.2.2.2"),
            ],
            &[xff, ("cf-connecting-ip", "1.1.1.1, 2.2.2.2")],
            &[xff, ("cf-connecting-ip", "unknown")],
        ];
        for pairs in cases {
            assert_eq!(
                resolve(&config, "172.31.8.9", pairs),
                ip("198.51.100.5"),
                "{pairs:?}"
            );
        }
    }

    #[test]
    fn a_forwarded_loopback_or_unspecified_address_is_never_believed() {
        let config = config(&["10.0.0.0/8"], Some("cf-connecting-ip"));
        for forged in [
            "127.0.0.1",
            "127.8.8.8",
            "::1",
            "::ffff:127.0.0.1",
            "0.0.0.0",
            "::",
        ] {
            let xff = [("x-forwarded-for", forged)];
            assert_eq!(
                resolve(&config, "10.0.0.5", &xff),
                ip("10.0.0.5"),
                "{forged}"
            );
            let both = [
                ("x-forwarded-for", "203.0.113.7"),
                ("cf-connecting-ip", forged),
            ];
            assert_eq!(
                resolve(&config, "10.0.0.5", &both),
                ip("203.0.113.7"),
                "{forged}"
            );
        }
    }

    #[test]
    fn a_loopback_peer_stays_loopback() {
        let config = config(&["10.0.0.0/8"], None);
        for peer in ["127.0.0.1", "::1"] {
            let key = config.limit_key(
                Some(SocketAddr::new(ip(peer), 4321)),
                &headers(&[("x-forwarded-for", "203.0.113.7")]),
            );
            assert!(key.is_loopback(), "{peer}: {key}");
        }
    }

    #[test]
    fn an_ipv6_client_is_limited_by_its_slash_64() {
        let config = config(&["10.0.0.0/8"], Some("cf-connecting-ip"));
        let key = |client: &str| {
            config.limit_key(
                Some(SocketAddr::new(ip("10.0.0.5"), 4321)),
                &headers(&[("cf-connecting-ip", client)]),
            )
        };
        assert_eq!(key("2001:db8:1:2:aaaa::1"), ip("2001:db8:1:2::"));
        assert_eq!(key("2001:db8:1:2:bbbb::9"), key("2001:db8:1:2:aaaa::1"));
        assert_ne!(key("2001:db8:1:3::1"), key("2001:db8:1:2::1"));
        assert_eq!(key("::ffff:203.0.113.7"), ip("203.0.113.7"));
        assert_eq!(
            config.limit_key(
                Some(SocketAddr::new(ip("2001:db8::7"), 1)),
                &HeaderMap::new()
            ),
            ip("2001:db8::")
        );
    }

    #[test]
    fn without_a_peer_every_request_shares_loopback() {
        let config = config(&["10.0.0.0/8"], None);
        let headers = headers(&[("x-forwarded-for", "203.0.113.7")]);
        assert_eq!(
            config.client_ip(None, &headers),
            IpAddr::from([127, 0, 0, 1])
        );
    }

    #[test]
    fn a_network_that_says_nothing_of_who_is_a_proxy_is_refused() {
        let refused = |network: &str| check(&[network.parse().unwrap()]).unwrap_err();
        for all in ["0.0.0.0/0", "::/0"] {
            assert_eq!(refused(all), BadNetwork::Everyone(all.parse().unwrap()));
        }
        let mapped = "::ffff:10.0.0.0/104";
        assert_eq!(refused(mapped), BadNetwork::Mapped(mapped.parse().unwrap()));
        assert!(TrustedProxyConfig::new(vec![mapped.parse().unwrap()], None).is_err());
    }
}
