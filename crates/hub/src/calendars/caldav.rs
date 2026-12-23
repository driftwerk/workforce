//! CalDAV as iCloud speaks it: finding an Apple ID's calendars from its
//! principal, reading a calendar's events by time range, by sync token or
//! by each resource's version, and writing one resource only while it is
//! still the version read. The Apple ID and its app-specific password are
//! only ever sent over https to iCloud's own hosts.

use std::time::Duration;

use chrono::{DateTime, Utc};
use quick_xml::events::{BytesRef, Event};
use reqwest::header::{HeaderMap, HeaderValue, ETAG, LOCATION};
use reqwest::{Method, StatusCode};
use url::Url;

pub const ICLOUD: &str = "https://caldav.icloud.com/";
const ASK_FOR: Duration = Duration::from_secs(30);
const MOST_REDIRECTS: usize = 3;
const MOST_BYTES: usize = 32 * 1024 * 1024;
/// The most resources one multiget asks for.
const MOST_AT_ONCE: usize = 50;

/// An Apple ID and the app-specific password made for Desk.
#[derive(Clone, PartialEq, Eq)]
pub struct Login {
    pub apple_id: String,
    pub password: String,
}

impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login")
            .field("apple_id", &self.apple_id)
            .finish_non_exhaustive()
    }
}

/// Why a CalDAV request didn't do what it asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failed {
    /// The Apple ID or its password was refused.
    Refused,
    /// The resource changed since it was read.
    Changed,
    /// It isn't there.
    Gone,
    /// The sync token is no longer good: read everything again.
    Stale,
    Other(String),
}

impl Failed {
    pub fn said(&self) -> String {
        match self {
            Self::Refused => REFUSED.into(),
            Self::Changed => "It changed in iCloud since it was last read, so nothing was changed; read it again \
                 and try once more."
                .into(),
            Self::Gone => "iCloud says it isn't there any more.".into(),
            Self::Stale => "iCloud asked for the whole calendar to be read again.".into(),
            Self::Other(said) => said.clone(),
        }
    }
}

pub const REFUSED: &str = "Apple didn't accept that Apple ID and app-specific password. Check \
     them, or make a new app-specific password.";

/// One of the Apple ID's calendars.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub href: String,
    pub name: String,
    pub colour: Option<String>,
    pub writable: bool,
}

/// One resource: where it is, its version, and what it holds when asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    pub href: String,
    pub etag: String,
    pub text: Option<String>,
}

/// What changed since a sync token: resources changed (with their
/// versions), resources gone, and the token to ask with next.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Delta {
    pub changed: Vec<Resource>,
    pub removed: Vec<String>,
    pub token: Option<String>,
}

/// What a write may overwrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    /// Nothing: it is new.
    Nothing,
    /// The version read.
    Version(String),
}

/// A CalDAV server: iCloud, or a test's.
pub struct Dav {
    http: reqwest::Client,
    base: Url,
    trusted: fn(&Url) -> bool,
}

/// Whether `url` is iCloud's, over https.
pub fn icloud_host(url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|h| h == "icloud.com" || h.ends_with(".icloud.com"))
}

impl Dav {
    pub fn icloud() -> Self {
        Self::at(
            Url::parse(ICLOUD).unwrap_or_else(|_| unreachable!("iCloud's address is a URL")),
            icloud_host,
        )
    }

    /// The server at `base`, sent credentials only where `trusted` says.
    pub fn at(base: Url, trusted: fn(&Url) -> bool) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(ASK_FOR)
                .user_agent("workforce-desk")
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
            base,
            trusted,
        }
    }

    fn resolve(&self, href: &str) -> Result<Url, Failed> {
        self.base
            .join(href)
            .map_err(|_| Failed::Other(format!("iCloud gave an address I can't read ({href}).")))
    }

    async fn send(
        &self,
        login: &Login,
        method: &str,
        href: &str,
        depth: Option<&str>,
        body: Option<String>,
        extra: &[(&'static str, String)],
    ) -> Result<Answer, Failed> {
        let method = Method::from_bytes(method.as_bytes())
            .map_err(|_| Failed::Other(format!("{method} isn't a request")))?;
        let mut url = self.resolve(href)?;
        for _ in 0..=MOST_REDIRECTS {
            if !(self.trusted)(&url) {
                return Err(Failed::Other(
                    "iCloud pointed somewhere that isn't iCloud, so nothing was sent there.".into(),
                ));
            }
            let mut headers = HeaderMap::new();
            if let Some(depth) = depth {
                headers.insert("Depth", HeaderValue::from_static(depth_value(depth)));
            }
            for (name, value) in extra {
                if let Ok(v) = HeaderValue::from_str(value) {
                    headers.insert(*name, v);
                }
            }
            if body.is_some() {
                headers.insert(
                    reqwest::header::CONTENT_TYPE,
                    HeaderValue::from_static(match method.as_str() {
                        "PUT" => "text/calendar; charset=utf-8",
                        _ => "application/xml; charset=utf-8",
                    }),
                );
            }
            let mut request = self
                .http
                .request(method.clone(), url.clone())
                .basic_auth(&login.apple_id, Some(&login.password))
                .headers(headers);
            if let Some(body) = &body {
                request = request.body(body.clone());
            }
            let response = request.send().await.map_err(|e| {
                Failed::Other(format!("iCloud couldn't be reached: {}.", e.without_url()))
            })?;
            let status = response.status();
            if status.is_redirection() {
                let next = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|l| l.to_str().ok())
                    .and_then(|l| url.join(l).ok())
                    .ok_or_else(|| Failed::Other("iCloud redirected nowhere.".into()))?;
                url = next;
                continue;
            }
            return Answer::read(url, response).await;
        }
        Err(Failed::Other("iCloud redirected too many times.".into()))
    }

    /// The calendars of the Apple ID, from its principal's calendar home.
    pub async fn calendars(&self, login: &Login) -> Result<Vec<Remote>, Failed> {
        let asked = self
            .send(
                login,
                "PROPFIND",
                self.base.as_str(),
                Some("0"),
                Some(PRINCIPAL.into()),
                &[],
            )
            .await?;
        let principal = asked
            .multistatus()?
            .first("current-user-principal")
            .and_then(|n| n.first("href"))
            .and_then(|h| asked.url.join(&h.trimmed()).ok())
            .ok_or_else(|| Failed::Other("iCloud didn't say whose calendars these are.".into()))?;
        let home = self
            .send(
                login,
                "PROPFIND",
                principal.as_str(),
                Some("0"),
                Some(HOME.into()),
                &[],
            )
            .await?;
        let home_href = home
            .multistatus()?
            .first("calendar-home-set")
            .and_then(|n| n.first("href"))
            .map(Node::trimmed)
            .ok_or_else(|| Failed::Other("iCloud didn't say where the calendars are.".into()))?;
        let home_url = home
            .url
            .join(&home_href)
            .map_err(|_| Failed::Other("iCloud gave a calendar home I can't read.".into()))?;
        let listed = self
            .send(
                login,
                "PROPFIND",
                home_url.as_str(),
                Some("1"),
                Some(LIST.into()),
                &[],
            )
            .await?;
        let base = listed.url.clone();
        Ok(listed
            .multistatus()?
            .children("response")
            .filter_map(|response| {
                let prop = ok_prop(response)?;
                let calendar = prop
                    .first("resourcetype")
                    .is_some_and(|t| t.first("calendar").is_some());
                let events = prop
                    .first("supported-calendar-component-set")
                    .is_none_or(|set| {
                        set.children("comp").any(|c| {
                            c.attr("name")
                                .is_some_and(|n| n.eq_ignore_ascii_case("VEVENT"))
                        })
                    });
                let href = base.join(&response.first("href")?.trimmed()).ok()?;
                (calendar && events).then(|| Remote {
                    name: prop
                        .first("displayname")
                        .map(Node::trimmed)
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| "iCloud calendar".into()),
                    colour: prop.first("calendar-color").map(Node::trimmed),
                    writable: prop.first("current-user-privilege-set").is_none_or(|set| {
                        set.all("privilege").iter().any(|p| {
                            p.first("write").is_some()
                                || p.first("all").is_some()
                                || p.first("write-content").is_some()
                        })
                    }),
                    href: href.to_string(),
                })
            })
            .collect())
    }

    /// A calendar's sync token and its version (`getctag`), where it has
    /// them.
    pub async fn versions(
        &self,
        login: &Login,
        href: &str,
    ) -> Result<(Option<String>, Option<String>), Failed> {
        let found = self
            .send(
                login,
                "PROPFIND",
                href,
                Some("0"),
                Some(VERSIONS.into()),
                &[],
            )
            .await?
            .multistatus()?;
        let prop = found.first("response").and_then(ok_prop);
        let text = |name: &str| {
            prop.and_then(|p| p.first(name))
                .map(Node::trimmed)
                .filter(|t| !t.is_empty())
        };
        Ok((text("sync-token"), text("getctag")))
    }

    /// The resources of a calendar with events within `[from, to)`, with
    /// what they hold when `data`.
    pub async fn within(
        &self,
        login: &Login,
        href: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        data: bool,
    ) -> Result<Vec<Resource>, Failed> {
        let body = query(from, to, data);
        let answer = self
            .send(login, "REPORT", href, Some("1"), Some(body), &[])
            .await?;
        Ok(resources(&answer.url, &answer.multistatus()?))
    }

    /// What changed in a calendar since `token`.
    pub async fn since(&self, login: &Login, href: &str, token: &str) -> Result<Delta, Failed> {
        let answer = self
            .send(login, "REPORT", href, None, Some(since(token)), &[])
            .await?;
        let found = answer.multistatus()?;
        let (removed, changed): (Vec<&Node>, Vec<&Node>) = found
            .children("response")
            .partition(|r| r.first("status").is_some_and(|s| s.text.contains(" 404")));
        Ok(Delta {
            changed: changed
                .into_iter()
                .filter_map(|r| resource(&answer.url, r))
                .collect(),
            removed: removed
                .into_iter()
                .filter_map(|r| href_of(&answer.url, r))
                .collect(),
            token: found.first("sync-token").map(Node::trimmed),
        })
    }

    /// What `hrefs` of a calendar hold, many at a time.
    pub async fn read(
        &self,
        login: &Login,
        href: &str,
        hrefs: &[String],
    ) -> Result<Vec<Resource>, Failed> {
        let mut read = Vec::new();
        for chunk in hrefs.chunks(MOST_AT_ONCE) {
            let answer = self
                .send(login, "REPORT", href, Some("1"), Some(multiget(chunk)), &[])
                .await?;
            read.extend(resources(&answer.url, &answer.multistatus()?));
        }
        Ok(read)
    }

    /// Keeps `text` at `href` while it is still as `expect` says; its new
    /// version, when the server says it.
    pub async fn put(
        &self,
        login: &Login,
        href: &str,
        text: String,
        expect: &Expect,
    ) -> Result<Option<String>, Failed> {
        let condition = match expect {
            Expect::Nothing => ("If-None-Match", "*".to_string()),
            Expect::Version(etag) => ("If-Match", etag.clone()),
        };
        let answer = self
            .send(login, "PUT", href, None, Some(text), &[condition])
            .await?;
        Ok(answer.etag)
    }

    /// Removes `href` while it is still at version `etag`.
    pub async fn delete(&self, login: &Login, href: &str, etag: &str) -> Result<(), Failed> {
        self.send(
            login,
            "DELETE",
            href,
            None,
            None,
            &[("If-Match", etag.to_string())],
        )
        .await
        .map(|_| ())
    }
}

fn depth_value(depth: &str) -> &'static str {
    match depth {
        "1" => "1",
        "infinity" => "infinity",
        _ => "0",
    }
}

struct Answer {
    url: Url,
    etag: Option<String>,
    body: String,
}

impl Answer {
    async fn read(url: Url, mut response: reqwest::Response) -> Result<Self, Failed> {
        let status = response.status();
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let too_large = || Failed::Other("iCloud's answer was larger than Desk takes.".into());
        if response
            .content_length()
            .is_some_and(|n| n > MOST_BYTES as u64)
        {
            return Err(too_large());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| Failed::Other(format!("iCloud stopped answering: {}.", e.without_url())))?
        {
            if body.len() + chunk.len() > MOST_BYTES {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }
        let body = String::from_utf8_lossy(&body).into_owned();
        match status {
            s if s.is_success() => Ok(Self { url, etag, body }),
            StatusCode::UNAUTHORIZED => Err(Failed::Refused),
            StatusCode::PRECONDITION_FAILED => Err(Failed::Changed),
            StatusCode::NOT_FOUND | StatusCode::GONE => Err(Failed::Gone),
            StatusCode::FORBIDDEN | StatusCode::CONFLICT if body.contains("valid-sync-token") => {
                Err(Failed::Stale)
            }
            s => Err(Failed::Other(format!("iCloud answered {s}."))),
        }
    }

    fn multistatus(&self) -> Result<Node, Failed> {
        Node::parse(&self.body)
            .map_err(|_| Failed::Other("iCloud's answer couldn't be read.".into()))
    }
}

fn ok_prop(response: &Node) -> Option<&Node> {
    response
        .children("propstat")
        .find(|p| p.first("status").is_none_or(|s| s.text.contains(" 200")))
        .and_then(|p| p.first("prop"))
}

fn href_of(base: &Url, response: &Node) -> Option<String> {
    base.join(&response.first("href")?.trimmed())
        .ok()
        .map(|u| u.to_string())
}

fn resource(base: &Url, response: &Node) -> Option<Resource> {
    let prop = ok_prop(response)?;
    Some(Resource {
        href: href_of(base, response)?,
        etag: prop.first("getetag")?.trimmed(),
        text: prop
            .first("calendar-data")
            .map(|d| d.text.clone())
            .filter(|t| !t.trim().is_empty()),
    })
}

fn resources(base: &Url, found: &Node) -> Vec<Resource> {
    found
        .children("response")
        .filter_map(|r| resource(base, r))
        .collect()
}

const PRINCIPAL: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:current-user-principal/></d:prop></d:propfind>"#;

const HOME: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><c:calendar-home-set/></d:prop></d:propfind>"#;

const LIST: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:a="http://apple.com/ns/ical/"><d:prop><d:resourcetype/><d:displayname/><a:calendar-color/><c:supported-calendar-component-set/><d:current-user-privilege-set/></d:prop></d:propfind>"#;

const VERSIONS: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:cs="http://calendarserver.org/ns/"><d:prop><d:sync-token/><cs:getctag/></d:prop></d:propfind>"#;

fn stamp(at: DateTime<Utc>) -> String {
    at.format("%Y%m%dT%H%M%SZ").to_string()
}

fn query(from: DateTime<Utc>, to: DateTime<Utc>, data: bool) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/>{}</d:prop><c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"><c:time-range start="{}" end="{}"/></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#,
        if data { "<c:calendar-data/>" } else { "" },
        stamp(from),
        stamp(to)
    )
}

fn since(token: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:sync-collection xmlns:d="DAV:"><d:sync-token>{}</d:sync-token><d:sync-level>1</d:sync-level><d:prop><d:getetag/></d:prop></d:sync-collection>"#,
        quick_xml::escape::escape(token)
    )
}

fn multiget(hrefs: &[String]) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-multiget xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/><c:calendar-data/></d:prop>{}</c:calendar-multiget>"#,
        hrefs
            .iter()
            .map(|h| {
                let path = Url::parse(h).map_or_else(|_| h.clone(), |u| u.path().to_string());
                format!("<d:href>{}</d:href>", quick_xml::escape::escape(&path))
            })
            .collect::<String>()
    )
}

/// An XML element as CalDAV's answers are read: its local name, its
/// attributes, its text and its children. Namespaces are left aside; the
/// names CalDAV uses don't clash.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Node {
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub text: String,
    pub children: Vec<Node>,
}

fn entity(reference: &BytesRef<'_>) -> Option<String> {
    if let Ok(Some(c)) = reference.resolve_char_ref() {
        return Some(c.to_string());
    }
    let name = reference.decode().ok()?;
    quick_xml::escape::resolve_predefined_entity(&name).map(str::to_string)
}

impl Node {
    fn opened(e: &quick_xml::events::BytesStart<'_>) -> Self {
        Self {
            name: String::from_utf8_lossy(e.local_name().as_ref()).into_owned(),
            attrs: e
                .attributes()
                .flatten()
                .map(|a| {
                    (
                        String::from_utf8_lossy(a.key.local_name().as_ref()).into_owned(),
                        a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            .map(|v| v.into_owned())
                            .unwrap_or_default(),
                    )
                })
                .collect(),
            ..Self::default()
        }
    }

    /// The root element of `xml`.
    pub fn parse(xml: &str) -> Result<Self, String> {
        let mut reader = quick_xml::Reader::from_str(xml);
        let mut open: Vec<Self> = vec![Self::default()];
        loop {
            match reader.read_event().map_err(|e| e.to_string())? {
                Event::Start(e) => open.push(Self::opened(&e)),
                Event::Empty(e) => {
                    let node = Self::opened(&e);
                    if let Some(parent) = open.last_mut() {
                        parent.children.push(node);
                    }
                }
                Event::End(_) => {
                    let node = open.pop().ok_or("an element closed that wasn't open")?;
                    open.last_mut()
                        .ok_or("an element closed that wasn't open")?
                        .children
                        .push(node);
                }
                Event::Text(t) => {
                    if let Some(node) = open.last_mut() {
                        node.text.push_str(&t.decode().map_err(|e| e.to_string())?);
                    }
                }
                Event::CData(t) => {
                    if let Some(node) = open.last_mut() {
                        node.text.push_str(&t.decode().map_err(|e| e.to_string())?);
                    }
                }
                Event::GeneralRef(r) => {
                    if let (Some(node), Some(text)) = (open.last_mut(), entity(&r)) {
                        node.text.push_str(&text);
                    }
                }
                Event::Eof => break,
                _ => {}
            }
        }
        open.pop()
            .and_then(|root| root.children.into_iter().next())
            .ok_or_else(|| "no XML in it".into())
    }

    pub fn trimmed(&self) -> String {
        self.text.trim().to_string()
    }

    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn children<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Self> {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// The first element named `name` at or below this one, depth first.
    pub fn first(&self, name: &str) -> Option<&Self> {
        self.children.iter().find_map(|c| {
            if c.name == name {
                Some(c)
            } else {
                c.first(name)
            }
        })
    }

    /// Every element named `name` below this one.
    pub fn all(&self, name: &str) -> Vec<&Self> {
        self.children
            .iter()
            .flat_map(|c| {
                std::iter::once(c)
                    .filter(|c| c.name == name)
                    .chain(c.all(name))
            })
            .collect()
    }
}
