use std::net::IpAddr;

use axum::http::HeaderMap;
use ipnetwork::{IpNetwork, Ipv6Network};
use workforce_client_address::TrustedProxyConfig;

/// The networks a client is counted under, and how many times one address's
/// limit each may have. An IPv6 client holds a whole /64 and often a /56 or
/// a /48, so each of those has a limit too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Client(Vec<(IpNetwork, u32)>);

impl Client {
    pub(crate) fn at(address: IpAddr) -> Self {
        // A listener for both kinds sees an IPv4 client as an IPv6 one.
        let address = address.to_canonical();
        Self(match address {
            IpAddr::V4(_) => vec![(address.into(), 1)],
            IpAddr::V6(address) => [(64, 1), (56, 4), (48, 8)]
                .into_iter()
                .filter_map(|(prefix, times)| {
                    let network = Ipv6Network::new(address, prefix).ok()?;
                    let start = Ipv6Network::new(network.network(), prefix).ok()?;
                    Some((start.into(), times))
                })
                .collect(),
        })
    }

    /// Each network, and its limit when one address's is `most`.
    pub(crate) fn limits(&self, most: u32) -> impl Iterator<Item = (IpNetwork, u32)> + '_ {
        self.0
            .iter()
            .map(move |(network, times)| (*network, most.saturating_mul(*times)))
    }
}

/// Whether `peer` looks like a proxy that should have been trusted, so its
/// clients are all counted as one.
pub(crate) fn overlooked(proxies: &TrustedProxyConfig, peer: IpAddr, headers: &HeaderMap) -> bool {
    headers.contains_key("x-forwarded-for") && !proxies.is_trusted(peer.to_canonical())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ipv6_client_is_counted_with_the_networks_it_may_hold() {
        let limits = |address: &str| -> Vec<_> {
            Client::at(address.parse().unwrap())
                .limits(10)
                .map(|(network, most)| (network.to_string(), most))
                .collect()
        };
        let of = |network: &str, most| (network.to_string(), most);
        for written in ["203.0.113.7", "::ffff:203.0.113.7"] {
            assert_eq!(limits(written), [of("203.0.113.7/32", 10)]);
        }
        assert_eq!(
            limits("2001:db8:1:2ff:3::7"),
            [
                of("2001:db8:1:2ff::/64", 10),
                of("2001:db8:1:200::/56", 40),
                of("2001:db8:1::/48", 80),
            ]
        );
    }

    #[test]
    fn a_header_from_a_peer_that_isnt_trusted_is_noticed() {
        let proxies = TrustedProxyConfig::new(vec!["10.0.0.0/8".parse().unwrap()], None).unwrap();
        let forwarded = HeaderMap::from_iter([(
            axum::http::HeaderName::from_static("x-forwarded-for"),
            axum::http::HeaderValue::from_static("203.0.113.7"),
        )]);
        let sees = |peer: &str, headers| overlooked(&proxies, peer.parse().unwrap(), headers);
        assert!(sees("172.16.0.1", &forwarded));
        assert!(!sees("::ffff:10.0.0.1", &forwarded));
        assert!(!sees("172.16.0.1", &HeaderMap::new()));
    }
}
