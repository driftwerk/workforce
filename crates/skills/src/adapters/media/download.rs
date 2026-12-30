//! Brings in a file from the address a provider gave for it. The address is
//! the provider's word, so it is held to what any outside address is: https,
//! public hosts only (as the connection is made and on every redirect), a
//! size cap counted as the bytes arrive, and a type read from the bytes.
//!
//! Such an address is often signed: whoever holds it can read the file. It
//! is never logged, put in an error or given to the model, and no key of
//! ours is ever sent to it.

use std::net::IpAddr;
use std::time::Duration;

use eyre::{bail, eyre, Result};
use workforce_agent::security::ssrf::{is_private_ip, Reach, BOT_USER_AGENT};

use super::stage::Media;
use super::Kind;

const TIMEOUT: Duration = Duration::from_secs(300);
/// Reading a finished file again costs nothing, so a dropped read is tried
/// again.
const TRIES: u32 = 3;

#[derive(Clone)]
pub struct Downloader {
    http: reqwest::Client,
    /// Hosts reached whatever their address, over http too: a test's.
    trusted: Vec<String>,
}

/// Why a file couldn't be brought in.
#[derive(Debug)]
pub enum Unfetched {
    /// Trying again may do.
    Passing(eyre::Report),
    /// The address no longer gives it: it needs a new one.
    Gone(eyre::Report),
    /// It will never do: too big, or not that kind of file.
    Final(eyre::Report),
}

impl Unfetched {
    pub fn why(self) -> eyre::Report {
        match self {
            Self::Passing(e) | Self::Gone(e) | Self::Final(e) => e,
        }
    }
}

impl Downloader {
    /// Reaches public https addresses only.
    pub fn public() -> Result<Self> {
        Self::trusting(Vec::new())
    }

    /// [`Self::public`], and `hosts` too: for a fake provider on this
    /// computer.
    pub fn trusting(hosts: Vec<String>) -> Result<Self> {
        let http = Reach::with_private_hosts(hosts.iter().cloned())
            .guard(reqwest::Client::builder())
            .timeout(TIMEOUT)
            .https_only(hosts.is_empty())
            .user_agent(BOT_USER_AGENT)
            .build()
            .map_err(|e| eyre!("building the download client: {e}"))?;
        Ok(Self {
            http,
            trusted: hosts,
        })
    }

    /// The file of `kind` at `url`.
    pub async fn fetch(&self, url: &str, kind: Kind) -> Result<Media> {
        self.try_fetch(url, kind).await.map_err(Unfetched::why)
    }

    /// [`Self::fetch`], saying whether to try again.
    pub async fn try_fetch(&self, url: &str, kind: Kind) -> Result<Media, Unfetched> {
        self.fetch_within(url, kind, kind.max_bytes()).await
    }

    async fn fetch_within(&self, url: &str, kind: Kind, max: usize) -> Result<Media, Unfetched> {
        let url = self.allowed(url).map_err(Unfetched::Final)?;
        let mut tried = 1;
        loop {
            match self.once(&url, max).await {
                Ok(bytes) => {
                    let mime = kind.check(&bytes).map_err(Unfetched::Final)?;
                    return Ok(Media { bytes, mime });
                }
                Err(Unfetched::Passing(_)) if tried < TRIES => {
                    tokio::time::sleep(Duration::from_millis(500 * u64::from(tried))).await;
                    tried += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn allowed(&self, url: &str) -> Result<reqwest::Url> {
        let url = reqwest::Url::parse(url)
            .map_err(|_| eyre!("the provider gave no usable address for the file"))?;
        let host = url.host_str().unwrap_or_default();
        if self.trusted.iter().any(|h| h == host) {
            return Ok(url);
        }
        if url.scheme() != "https" {
            bail!("the provider's address for the file isn't https, so it wasn't fetched");
        }
        // A name is held to public addresses by the client's resolver; an
        // address written out never reaches it.
        let literal = host.trim_matches(['[', ']']).parse::<IpAddr>();
        if literal.is_ok_and(|ip| is_private_ip(&ip)) {
            bail!("the provider's address for the file is a private one, so it wasn't fetched");
        }
        Ok(url)
    }

    async fn once(&self, url: &reqwest::Url, max: usize) -> Result<Vec<u8>, Unfetched> {
        let unread = |e: reqwest::Error| {
            Unfetched::Passing(eyre!("the finished file couldn't be read: {}", plain(e)))
        };
        let too_big = || {
            Unfetched::Final(eyre!(
                "the finished file is over the {} MB limit",
                max / (1024 * 1024)
            ))
        };
        let mut response = self.http.get(url.clone()).send().await.map_err(unread)?;
        let status = response.status();
        if !status.is_success() {
            let e = eyre!("the finished file couldn't be read: the provider answered {status}");
            return Err(match status.is_server_error() || status.as_u16() == 429 {
                true => Unfetched::Passing(e),
                false => Unfetched::Gone(e),
            });
        }
        if response.content_length().is_some_and(|n| n > max as u64) {
            return Err(too_big());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(unread)? {
            if bytes.len() + chunk.len() > max {
                return Err(too_big());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

/// `e` and what caused it, without the address it was for.
fn plain(e: reqwest::Error) -> String {
    let e = e.without_url();
    std::error::Error::source(&e).map_or_else(|| e.to_string(), |cause| format!("{e}: {cause}"))
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";

    fn local() -> Downloader {
        Downloader::trusting(vec!["127.0.0.1".into()]).unwrap()
    }

    async fn serving(at: &str, answer: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(path(at))
            .respond_with(answer)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn a_file_comes_in_with_the_type_its_bytes_say() {
        let answer = ResponseTemplate::new(200).set_body_raw(PNG, "text/plain");
        let server = serving("/a", answer).await;
        let got = local()
            .fetch(&format!("{}/a", server.uri()), Kind::Image)
            .await
            .unwrap();
        assert_eq!((got.mime, got.bytes.as_slice()), ("image/png", PNG));
    }

    #[tokio::test]
    async fn a_file_of_another_kind_or_over_the_limit_is_refused() {
        let server = serving("/a", ResponseTemplate::new(200).set_body_bytes(PNG)).await;
        let url = format!("{}/a", server.uri());
        let wrong = local().fetch(&url, Kind::Video).await.unwrap_err();
        assert!(wrong.to_string().contains("not video"), "{wrong}");
        let big = local()
            .fetch_within(&url, Kind::Image, 4)
            .await
            .unwrap_err();
        assert!(matches!(big, Unfetched::Final(_)), "{big:?}");
        assert!(big.why().to_string().contains("limit"));
    }

    #[tokio::test]
    async fn private_and_plain_http_addresses_are_never_fetched() {
        let public = Downloader::public().unwrap();
        let server = serving("/a", ResponseTemplate::new(200).set_body_bytes(PNG)).await;
        for url in [
            format!("{}/a", server.uri()),
            "http://example.com/a.png".into(),
            "https://127.0.0.1/a.png".into(),
            "https://169.254.169.254/latest/meta-data".into(),
            "https://[::1]/a.png".into(),
            "https://localhost/a.png".into(),
            "file:///etc/hosts".into(),
            "nonsense".into(),
        ] {
            assert!(public.fetch(&url, Kind::Image).await.is_err(), "{url}");
        }
        // Refused for what they are, and not for failing to answer.
        for (url, why) in [
            ("https://127.0.0.1/a.png", "a private one"),
            ("https://10.0.0.1/a.png", "a private one"),
            ("https://169.254.169.254/latest/meta-data", "a private one"),
            ("https://[::1]/a.png", "a private one"),
            ("http://example.com/a.png", "isn't https"),
        ] {
            let e = public.allowed(url).unwrap_err().to_string();
            assert!(e.contains(why), "{url}: {e}");
        }
        assert!(public.allowed("https://example.com/a.png").is_ok());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Refused by the client itself, as one a redirect leads to must be:
    /// without that it would try to connect.
    #[tokio::test]
    async fn the_client_takes_nothing_but_https() {
        let client = Downloader::public().unwrap().http;
        let plain = client.get("http://example.invalid/a.png").send().await;
        assert!(plain.unwrap_err().is_builder());
    }

    #[tokio::test]
    async fn a_redirect_to_a_private_address_is_not_followed() {
        // One that would answer with an image, were it asked. Only the first
        // server's `127.0.0.1` is trusted.
        let inside = serving("/b", ResponseTemplate::new(200).set_body_bytes(PNG)).await;
        let port = inside.address().port();
        for to in ["localhost", "[::ffff:127.0.0.1]"] {
            let to = format!("http://{to}:{port}/b");
            let answer = ResponseTemplate::new(302).insert_header("location", to.as_str());
            let server = serving("/a", answer).await;
            let refused = local()
                .fetch(&format!("{}/a", server.uri()), Kind::Image)
                .await;
            assert!(refused.is_err(), "{to}");
        }
        assert!(inside.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_error_never_says_the_signed_address() {
        let server = serving("/gone", ResponseTemplate::new(403)).await;
        for at in [
            format!("{}/gone?sig=opensesame", server.uri()),
            "http://127.0.0.1:1/a?sig=opensesame".into(),
        ] {
            let e = local().fetch(&at, Kind::Image).await.unwrap_err();
            assert!(!format!("{e:#}").contains("opensesame"), "{e:#}");
        }
    }

    #[tokio::test]
    async fn a_dropped_read_is_tried_again() {
        let server = MockServer::start().await;
        Mock::given(path("/a"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/a"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(PNG))
            .mount(&server)
            .await;
        let got = local()
            .fetch(&format!("{}/a", server.uri()), Kind::Image)
            .await;
        assert!(got.is_ok());
    }
}
