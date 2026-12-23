use std::net::{IpAddr, Ipv6Addr};
use std::ops::ControlFlow;

use axum::http::HeaderMap;
use ipnetwork::IpNetwork;

const FORWARDED_FOR: &str = "x-forwarded-for";

/// The proxies whose word is taken for where a connection came from. With
/// none, the address that connected is the client, whatever it says.
#[derive(Debug, Clone, Default)]
pub struct TrustedProxies(Vec<IpNetwork>);

impl TrustedProxies {
    pub fn new(networks: Vec<IpNetwork>) -> eyre::Result<Self> {
        if let Some(all) = networks.iter().find(|network| network.prefix() == 0) {
            eyre::bail!(
                "the trusted proxies must not hold {all}: any client could then choose its own address"
            );
        }
        Ok(Self(networks))
    }

    fn trusts(&self, address: IpAddr) -> bool {
        self.0.iter().any(|network| network.contains(address))
    }

    /// The address to count a connection from `peer` under: an IPv6 client's
    /// /64, which one client holds whole.
    ///
    /// Each proxy adds the address it was reached from to the end of
    /// `X-Forwarded-For`, and what comes before is the client's own word. So
    /// the hops are read from the last, and the first that isn't a trusted
    /// proxy is the client. An unreadable hop ends the reading at the one
    /// after it.
    pub(crate) fn client(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        let peer = peer.to_canonical();
        let hops = std::iter::once(Some(peer)).chain(
            headers
                .get_all(FORWARDED_FOR)
                .iter()
                .rev()
                .flat_map(|line| line.to_str().unwrap_or_default().rsplit(','))
                .map(|hop| {
                    hop.trim()
                        .parse()
                        .ok()
                        .map(|hop: IpAddr| hop.to_canonical())
                }),
        );
        let client = hops.into_iter().try_fold(peer, |nearest, hop| match hop {
            Some(hop) if self.trusts(hop) => ControlFlow::Continue(hop),
            Some(hop) => ControlFlow::Break(hop),
            None => ControlFlow::Break(nearest),
        });
        match client {
            ControlFlow::Continue(IpAddr::V6(client)) | ControlFlow::Break(IpAddr::V6(client)) => {
                Ipv6Addr::from(u128::from(client) & (u128::MAX << 64)).into()
            }
            ControlFlow::Continue(client) | ControlFlow::Break(client) => client,
        }
    }

    /// Whether `peer` looks like a proxy that should have been trusted, so its
    /// clients are all counted as one.
    pub(crate) fn overlooks(&self, peer: IpAddr, headers: &HeaderMap) -> bool {
        headers.contains_key(FORWARDED_FOR) && !self.trusts(peer.to_canonical())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(proxies: &[&str], peer: &str, lines: &[&'static str]) -> String {
        let proxies = proxies.iter().map(|network| network.parse().unwrap());
        let headers = lines
            .iter()
            .map(|line| (FORWARDED_FOR.parse().unwrap(), line.parse().unwrap()))
            .collect();
        TrustedProxies::new(proxies.collect())
            .unwrap()
            .client(peer.parse().unwrap(), &headers)
            .to_string()
    }

    #[test]
    fn no_header_is_believed_unless_a_proxy_is_trusted() {
        let said = ["203.0.113.7"];
        assert_eq!(client(&[], "10.0.0.1", &said), "10.0.0.1");
        assert_eq!(
            client(&["10.0.0.0/8"], "198.51.100.5", &said),
            "198.51.100.5"
        );
        assert_eq!(client(&["10.0.0.0/8"], "10.0.0.1", &said), "203.0.113.7");
        assert_eq!(client(&["10.0.0.0/8"], "10.0.0.1", &[]), "10.0.0.1");
    }

    #[test]
    fn what_a_client_says_of_itself_loses_to_what_the_proxies_saw() {
        let proxies = ["10.0.0.0/8", "172.31.0.0/16"];
        for lines in [
            ["9.9.9.9, 203.0.113.7", "172.31.2.2, 10.1.1.1"].as_slice(),
            &["9.9.9.9, 203.0.113.7, 172.31.2.2"],
            &["nonsense, 203.0.113.7"],
        ] {
            assert_eq!(client(&proxies, "10.0.0.5", lines), "203.0.113.7");
        }
        assert_eq!(client(&proxies, "10.0.0.5", &["9.9.9.9, ?"]), "10.0.0.5");
        assert_eq!(
            client(&proxies, "10.0.0.5", &["9.9.9.9, ?, 10.2.2.2"]),
            "10.2.2.2"
        );
    }

    #[test]
    fn an_ipv6_client_is_its_whole_network() {
        assert_eq!(client(&[], "2001:db8::7", &[]), "2001:db8::");
        assert_eq!(client(&[], "::ffff:203.0.113.7", &[]), "203.0.113.7");
        assert_eq!(
            client(&["10.0.0.0/8"], "::ffff:10.0.0.5", &["2001:db8:1:2:3::7"]),
            "2001:db8:1:2::"
        );
    }

    #[test]
    fn trusting_every_address_is_refused() {
        for all in ["0.0.0.0/0", "::/0"] {
            assert!(TrustedProxies::new(vec![all.parse().unwrap()]).is_err());
        }
    }
}
