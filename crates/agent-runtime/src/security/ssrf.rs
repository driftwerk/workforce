//! SSRF (Server-Side Request Forgery) protection for outbound requests.
//!
//! Blocks requests to private/internal network addresses to prevent agents
//! from accessing internal services (NATS, Weaviate, metadata endpoints, etc.).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue, USER_AGENT};

/// User-agent every agent-initiated outbound request identifies itself with.
pub const BOT_USER_AGENT: &str = "Workforce/1.0 (bot)";

/// Maximum redirect hops followed when redirects are enabled.
const MAX_REDIRECTS: usize = 10;

/// Build an HTTP client that connects only to public addresses, on the first
/// request and on every redirect hop.
///
/// A name is resolved as the connection is made and only its public addresses
/// are used, so one whose answer turns private after [`check_url_for_ssrf`]
/// passed it (DNS rebinding) is never reached. An address written into the URL
/// is never resolved: callers still run [`check_url_for_ssrf`] first, and each
/// redirect hop is re-checked here.
///
/// Connections are always direct: a proxy named by the environment or the
/// system would look the name up itself, out of reach of that rule.
///
/// `follow_redirects` is `false` for a request carrying credentials — `reqwest`
/// does not strip a manually-set `Authorization` header across a cross-host
/// redirect, so following one would hand the credential to whatever host the
/// target names.
pub fn ssrf_safe_client(timeout: Duration, follow_redirects: bool) -> reqwest::Client {
    builder(timeout, follow_redirects)
        .build()
        .expect("failed to build HTTP client")
}

/// The addresses a client may connect to: any public one, and those of the
/// private hosts it names.
#[derive(Debug, Clone, Default)]
pub struct Reach {
    private_hosts: Arc<[String]>,
}

impl Reach {
    /// `hosts` as a URL writes them: lowercase, an IPv6 address in brackets.
    pub fn with_private_hosts(hosts: impl IntoIterator<Item = String>) -> Self {
        Self {
            private_hosts: hosts.into_iter().collect(),
        }
    }

    fn names(&self, host: &str) -> bool {
        self.private_hosts.iter().any(|h| h == host)
    }

    /// Whether `url` names a private IP address outside this reach. One given
    /// as a name is left to the resolver, which an address never goes through.
    fn refuses_address(&self, url: &url::Url) -> bool {
        let ip = match url.host() {
            Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip),
            Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip),
            _ => return false,
        };
        is_private_ip(&ip) && !url.host_str().is_some_and(|h| self.names(h))
    }

    /// Hold `client` to this reach: as each connection is made, on every
    /// redirect hop, and never through a proxy.
    pub fn guard(&self, client: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        let hops = self.clone();
        client
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= MAX_REDIRECTS {
                    attempt.error("too many redirects")
                } else if hops.refuses_address(attempt.url()) {
                    attempt.error("Redirect blocked: it leads to a private address")
                } else {
                    attempt.follow()
                }
            }))
            .dns_resolver(Arc::new(self.clone()))
            .no_proxy()
    }
}

impl reqwest::dns::Resolve for Reach {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let reach = self.clone();
        Box::pin(async move {
            let host = name.as_str().to_string();
            let found = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let allowed: Vec<SocketAddr> = if reach.names(&host) {
                found.collect()
            } else {
                public_only(found)
            };
            if allowed.is_empty() {
                return Err(format!("{host} resolves to no public address").into());
            }
            Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn public_only(addrs: impl Iterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    addrs.filter(|addr| !is_private_ip(&addr.ip())).collect()
}

fn builder(timeout: Duration, follow_redirects: bool) -> reqwest::ClientBuilder {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(BOT_USER_AGENT));
    let guarded = Reach::default().guard(
        reqwest::Client::builder()
            .default_headers(headers)
            .timeout(timeout),
    );
    if follow_redirects {
        guarded
    } else {
        guarded.redirect(reqwest::redirect::Policy::none())
    }
}

/// Where a URL's host is, by the addresses it resolves to now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    Public,
    /// At least one of its addresses is private.
    Private,
    Unresolved,
}

pub async fn locate(url: &url::Url) -> Location {
    let Some(host) = url.host_str().map(str::to_string) else {
        return Location::Unresolved;
    };
    let port = url.port_or_known_default().unwrap_or(80);
    match tokio::task::spawn_blocking(move || resolve_host(&host, port)).await {
        Ok(Ok(addrs)) if addrs.iter().any(is_private_ip) => Location::Private,
        Ok(Ok(_)) => Location::Public,
        _ => Location::Unresolved,
    }
}

/// Check if a URL's resolved IP address is in a private/internal range.
/// Returns an error message if the IP is blocked, Ok(()) if it's safe.
pub fn check_url_for_ssrf(url: &url::Url) -> Result<(), String> {
    let host = url
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?;

    // Try to resolve the hostname to IP addresses
    let addrs = resolve_host(host, url.port_or_known_default().unwrap_or(80))?;

    for addr in &addrs {
        if is_private_ip(addr) {
            return Err(format!(
                "Blocked: URL resolves to private/internal address {addr}. \
                 Requests to internal networks are not allowed."
            ));
        }
    }

    Ok(())
}

/// Resolve a hostname to IP addresses.
fn resolve_host(host: &str, port: u16) -> Result<Vec<IpAddr>, String> {
    // First check if it's already an IP address
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![ip]);
    }

    // DNS resolution
    let socket_addrs: Vec<_> = format!("{host}:{port}")
        .to_socket_addrs()
        .map_err(|e| format!("Failed to resolve hostname '{host}': {e}"))?
        .collect();

    if socket_addrs.is_empty() {
        return Err(format!(
            "Hostname '{host}' did not resolve to any addresses"
        ));
    }

    Ok(socket_addrs.into_iter().map(|sa| sa.ip()).collect())
}

/// Check if an IP address is in a private, reserved, or internal range.
pub fn is_private_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(ipv4) => is_private_ipv4(ipv4),
        IpAddr::V6(ipv6) => is_private_ipv6(ipv6),
    }
}

fn is_private_ipv4(ip: &Ipv4Addr) -> bool {
    let octets = ip.octets();

    // Loopback: 127.0.0.0/8
    if octets[0] == 127 {
        return true;
    }

    // Private RFC1918: 10.0.0.0/8
    if octets[0] == 10 {
        return true;
    }

    // Private RFC1918: 172.16.0.0/12
    if octets[0] == 172 && (16..=31).contains(&octets[1]) {
        return true;
    }

    // Private RFC1918: 192.168.0.0/16
    if octets[0] == 192 && octets[1] == 168 {
        return true;
    }

    // Link-local: 169.254.0.0/16 (includes cloud metadata at 169.254.169.254)
    if octets[0] == 169 && octets[1] == 254 {
        return true;
    }

    // CGNAT: 100.64.0.0/10
    if octets[0] == 100 && (64..=127).contains(&octets[1]) {
        return true;
    }

    // Unspecified: 0.0.0.0
    if ip.is_unspecified() {
        return true;
    }

    // Broadcast: 255.255.255.255
    if ip.is_broadcast() {
        return true;
    }

    // Multicast: 224.0.0.0/4
    if octets[0] >= 224 && octets[0] <= 239 {
        return true;
    }

    // Reserved for future use: 240.0.0.0/4
    if octets[0] >= 240 {
        return true;
    }

    // Benchmarking: 198.18.0.0/15 (RFC 2544)
    if octets[0] == 198 && (octets[1] == 18 || octets[1] == 19) {
        return true;
    }

    // Protocol assignments: 192.0.0.0/24
    if octets[0] == 192 && octets[1] == 0 && octets[2] == 0 {
        return true;
    }

    false
}

fn is_private_ipv6(ip: &Ipv6Addr) -> bool {
    // Loopback: ::1
    if ip.is_loopback() {
        return true;
    }

    // Unspecified: ::
    if ip.is_unspecified() {
        return true;
    }

    // IPv4-mapped IPv6: ::ffff:x.x.x.x
    if let Some(ipv4) = ip.to_ipv4_mapped() {
        return is_private_ipv4(&ipv4);
    }

    let segments = ip.segments();

    // Unique Local Address (ULA): fc00::/7
    if segments[0] & 0xfe00 == 0xfc00 {
        return true;
    }

    // Multicast: ff00::/8
    if ip.is_multicast() {
        return true;
    }

    // NAT64: 64:ff9b::/96 — check if embedded IPv4 is private
    if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        let [.., a, b, c, d] = ip.octets();
        return is_private_ipv4(&Ipv4Addr::new(a, b, c, d));
    }

    // Link-local: fe80::/10
    if segments[0] & 0xffc0 == 0xfe80 {
        return true;
    }

    // 6to4: 2002::/16 — check if embedded IPv4 is private
    if segments[0] == 0x2002 {
        let embedded_ipv4 = Ipv4Addr::new(
            (segments[1] >> 8) as u8,
            segments[1] as u8,
            (segments[2] >> 8) as u8,
            segments[2] as u8,
        );
        if is_private_ipv4(&embedded_ipv4) {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_resolver_refuses_a_name_with_no_public_address() {
        use reqwest::dns::Resolve as _;
        let refused = Reach::default()
            .resolve("localhost".parse().unwrap())
            .await
            .err()
            .map(|e| e.to_string());
        assert_eq!(
            refused.as_deref(),
            Some("localhost resolves to no public address")
        );
    }

    #[test]
    fn only_the_public_addresses_of_an_answer_are_used() {
        let answer = [
            "10.0.0.1:0",
            "93.184.216.34:0",
            "[::1]:0",
            "[2606:4700::1]:0",
        ]
        .map(|a| a.parse().unwrap());
        assert_eq!(public_only(answer.into_iter()), [answer[1], answer[3]]);
    }

    #[tokio::test]
    async fn a_public_address_still_resolves() {
        use reqwest::dns::Resolve as _;
        let addrs: Vec<_> = Reach::default()
            .resolve("1.1.1.1".parse().unwrap())
            .await
            .unwrap()
            .map(|addr| addr.ip())
            .collect();
        assert_eq!(addrs, [IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))]);
    }

    #[tokio::test]
    async fn a_redirect_to_a_name_that_leads_somewhere_private_never_connects() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let private = format!("http://localhost:{}/private", server.address().port());
        Mock::given(path("/hop"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", private))
            .mount(&server)
            .await;
        let hop = builder(Duration::from_secs(5), true)
            .build()
            .unwrap()
            .get(format!("{}/hop", server.uri()))
            .send()
            .await;
        assert!(hop.unwrap_err().is_connect());
        let reached: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect();
        assert_eq!(reached, ["/hop"]);
    }

    #[tokio::test]
    async fn a_reach_covers_the_private_hosts_it_names_and_no_others() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let by_name = format!("http://localhost:{}/there", server.address().port());
        Mock::given(path("/hop"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", by_name.as_str()))
            .mount(&server)
            .await;
        Mock::given(path("/hop-by-address"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/there", server.uri())),
            )
            .mount(&server)
            .await;
        Mock::given(path("/there"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let client = |hosts: &[&str]| {
            Reach::with_private_hosts(hosts.iter().map(ToString::to_string))
                .guard(reqwest::Client::builder())
                .build()
                .unwrap()
        };
        let hop = format!("{}/hop", server.uri());

        let named = client(&["localhost"]);
        assert!(named
            .get(&by_name)
            .send()
            .await
            .unwrap()
            .status()
            .is_success());
        assert!(named.get(&hop).send().await.unwrap().status().is_success());

        let other = client(&["127.0.0.1"]);
        assert!(other.get(&by_name).send().await.unwrap_err().is_connect());
        assert!(other.get(&hop).send().await.unwrap_err().is_connect());

        let by_address = format!("{}/hop-by-address", server.uri());
        assert!(named
            .get(&by_address)
            .send()
            .await
            .unwrap_err()
            .is_redirect());
        assert!(other
            .get(&by_address)
            .send()
            .await
            .unwrap()
            .status()
            .is_success());
    }

    #[tokio::test]
    async fn a_url_is_located_by_what_its_host_resolves_to() {
        for (url, location) in [
            ("https://93.184.216.34/", Location::Public),
            ("https://[2606:4700::1]/", Location::Public),
            ("http://10.0.0.1:8080/", Location::Private),
            ("http://[::1]/", Location::Private),
            ("http://localhost/", Location::Private),
            ("https://mcp.invalid/", Location::Unresolved),
        ] {
            assert_eq!(locate(&url.parse().unwrap()).await, location, "{url}");
        }
    }

    /// `reqwest` lists a client's proxies, the system's included, in its
    /// `Debug` whenever it has any. Setting a proxy variable here would leak
    /// into tests running alongside.
    #[test]
    fn no_proxy_resolves_names_for_the_client() {
        for follow_redirects in [true, false] {
            let client = ssrf_safe_client(Duration::from_secs(5), follow_redirects);
            assert!(!format!("{client:?}").contains("proxies"), "{client:?}");
        }
        assert!(format!("{:?}", reqwest::Client::new()).contains("proxies"));
    }

    #[test]
    fn blocks_loopback_v4() {
        assert!(is_private_ip(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_private_ip(&IpAddr::V4(Ipv4Addr::new(127, 1, 2, 3))));
    }

    #[test]
    fn blocks_rfc1918() {
        assert!(is_private_ip(&IpAddr::V4(Ipv4Addr::new(10, 0, 1, 20))));
        assert!(is_private_ip(&IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
        assert!(is_private_ip(&IpAddr::V4(Ipv4Addr::new(172, 31, 255, 255))));
        assert!(is_private_ip(&IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
    }

    #[test]
    fn blocks_link_local() {
        assert!(is_private_ip(&IpAddr::V4(Ipv4Addr::new(
            169, 254, 169, 254
        ))));
        assert!(is_private_ip(&IpAddr::V4(Ipv4Addr::new(169, 254, 0, 1))));
    }

    #[test]
    fn blocks_cgnat() {
        assert!(is_private_ip(&IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_private_ip(&IpAddr::V4(Ipv4Addr::new(
            100, 127, 255, 255
        ))));
    }

    #[test]
    fn allows_public_ips() {
        assert!(!is_private_ip(&IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!is_private_ip(&IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(!is_private_ip(&IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))));
    }

    #[test]
    fn blocks_loopback_v6() {
        assert!(is_private_ip(&IpAddr::V6(Ipv6Addr::LOCALHOST)));
    }

    #[test]
    fn blocks_unspecified() {
        assert!(is_private_ip(&IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
        assert!(is_private_ip(&IpAddr::V6(Ipv6Addr::UNSPECIFIED)));
    }

    #[test]
    fn blocks_ula_v6() {
        let ip: Ipv6Addr = "fd00::1".parse().unwrap();
        assert!(is_private_ip(&IpAddr::V6(ip)));
    }

    #[test]
    fn blocks_link_local_v6() {
        let ip: Ipv6Addr = "fe80::1".parse().unwrap();
        assert!(is_private_ip(&IpAddr::V6(ip)));
    }

    #[test]
    fn blocks_multicast_v6() {
        assert!(is_private_ip(&"ff02::1".parse().unwrap()));
    }

    #[test]
    fn a_nat64_address_is_judged_by_the_ipv4_it_carries() {
        assert!(is_private_ip(&"64:ff9b::169.254.169.254".parse().unwrap()));
        assert!(!is_private_ip(&"64:ff9b::8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn check_url_blocks_private() {
        let url = url::Url::parse("http://127.0.0.1:8222/healthz").unwrap();
        assert!(check_url_for_ssrf(&url).is_err());

        let url = url::Url::parse("http://10.20.0.5:4222").unwrap();
        assert!(check_url_for_ssrf(&url).is_err());

        let url = url::Url::parse("http://169.254.169.254/latest/meta-data/").unwrap();
        assert!(check_url_for_ssrf(&url).is_err());
    }

    #[test]
    fn check_url_allows_public() {
        let url = url::Url::parse("https://example.com").unwrap();
        assert!(check_url_for_ssrf(&url).is_ok());
    }
}
