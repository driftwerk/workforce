//! Reading one message a part at a time: its BODYSTRUCTURE first, then only
//! the text it shows, and a single file when one is asked for. The raw
//! message, images and all, is never fetched whole; each part comes in
//! chunks, and a connection that drops partway is reconnected once and the
//! read carried on from where it was.

use async_imap::imap_proto::types::{BodyParams, BodyStructure, ContentEncoding};
use async_imap::types::Fetch;
use tracing::warn;
use workforce_agent::security::external_content::wrap_external_content;
use workforce_agent::tools::image_view::{within_view_cap, MAX_VIEW_BYTES};
use workforce_common::text::format_size;

use super::error::EmailError;
use super::session::MessageParts;
use super::tools::{cow_to_string, format_address_list, join_bodies, part_filename, truncate_body};

/// The id of the message itself, as a part.
const ROOT: &str = "0";

/// The IMAP part number of `parent`'s `index`th part, counted from 1.
fn child_path(parent: &str, index: usize) -> String {
    match parent {
        ROOT => index.to_string(),
        _ => format!("{parent}.{index}"),
    }
}

/// How much of a message one call fetches, and in what steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The most one FETCH asks for.
    pub chunk: u64,
    /// The most of a message's text, still transfer-encoded, one read fetches.
    pub text: u64,
    /// The characters of a thread kept before its older quoted messages are
    /// left out.
    pub thread: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            chunk: 512 * 1024,
            text: 2 * 1024 * 1024,
            thread: 20_000,
        }
    }
}

/// One part of a message as its BODYSTRUCTURE describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// The part's id: its IMAP part number (`1`, `2.1`), `0` for the
    /// message itself.
    pub section: String,
    /// Lowercase `type/subtype`.
    pub mime_type: String,
    pub params: Vec<(String, String)>,
    /// The disposition (lowercase) and its parameters.
    pub disposition: Option<(String, Vec<(String, String)>)>,
    /// The lowercase Content-Transfer-Encoding.
    pub encoding: String,
    /// The part's size as stored, still transfer-encoded.
    pub octets: u64,
    pub children: Vec<Node>,
}

impl Node {
    /// The section a FETCH names this part by.
    fn spec(&self) -> &str {
        match self.section.as_str() {
            ROOT => "TEXT",
            section => section,
        }
    }

    fn is_multipart(&self) -> bool {
        self.mime_type.starts_with("multipart/")
    }

    fn is_attachment(&self) -> bool {
        self.disposition
            .as_ref()
            .is_some_and(|(kind, _)| kind == "attachment")
    }

    /// The part's size once decoded: base64 carries 57 bytes in each 78 of
    /// its lines, and a multipart about what its parts do.
    fn decoded_size(&self) -> u64 {
        match self.encoding.as_str() {
            _ if self.is_multipart() => self.children.iter().map(Node::decoded_size).sum(),
            "base64" => self.octets * 57 / 78,
            _ => self.octets,
        }
    }

    /// The part's MIME header, rebuilt from its BODYSTRUCTURE, so its fetched
    /// body decodes as the raw part would.
    fn mime_header(&self) -> String {
        let content_type = with_params(&self.mime_type, &self.params);
        let disposition = self
            .disposition
            .as_ref()
            .map(|(kind, params)| format!("Content-Disposition: {}\r\n", with_params(kind, params)))
            .unwrap_or_default();
        format!(
            "Content-Type: {content_type}\r\nContent-Transfer-Encoding: {}\r\n{disposition}\r\n",
            header_safe(&self.encoding)
        )
    }

    /// `read` over this part with `body` as its fetched body.
    fn parsed<R>(&self, body: &[u8], read: impl FnOnce(&mailparse::ParsedMail) -> R) -> Option<R> {
        let raw = [self.mime_header().as_bytes(), body].concat();
        mailparse::parse_mail(&raw).ok().map(|mail| read(&mail))
    }

    fn filename(&self) -> String {
        self.parsed(b"", |mail| {
            part_filename(mail, &mail.get_content_disposition())
        })
        .unwrap_or_else(|| "unnamed".to_string())
    }

    fn text(&self, body: &[u8]) -> String {
        self.parsed(body, |mail| mail.get_body().ok())
            .flatten()
            .unwrap_or_else(|| String::from_utf8_lossy(body).into_owned())
    }

    /// The part's file as fetched `body` decodes; a multipart's is its body
    /// as it stands, parts and boundaries.
    fn bytes(&self, body: &[u8]) -> Vec<u8> {
        match self.is_multipart() {
            true => body.to_vec(),
            false => self
                .parsed(body, |mail| mail.get_body_raw().ok())
                .flatten()
                .unwrap_or_else(|| body.to_vec()),
        }
    }
}

/// `value` with its parameters: an RFC 2231 `key*` one as it came, one
/// with text past ASCII in RFC 2231 form, and the rest quoted.
fn with_params(value: &str, params: &[(String, String)]) -> String {
    params
        .iter()
        .fold(header_safe(value), |header, (key, value)| {
            let (key, value) = (header_safe(key), header_safe(value));
            match (key.ends_with('*'), value.is_ascii()) {
                (true, _) => format!("{header}; {key}={value}"),
                (false, false) => format!("{header}; {key}*=UTF-8''{}", percent_encoded(&value)),
                (false, true) => format!(
                    "{header}; {key}=\"{}\"",
                    value.replace('\\', "\\\\").replace('"', "\\\"")
                ),
            }
        })
}

/// `value` as an RFC 2231 extended value: its UTF-8 bytes, each one that is
/// not an attribute character percent-encoded.
fn percent_encoded(value: &str) -> String {
    value
        .bytes()
        .map(
            |b| match b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
                true => char::from(b).to_string(),
                false => format!("%{b:02X}"),
            },
        )
        .collect()
}

fn header_safe(text: &str) -> String {
    text.chars().filter(|c| !matches!(c, '\r' | '\n')).collect()
}

/// Sender, recipients, date and subject, as the envelope gives them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub from: String,
    pub to: String,
    pub cc: String,
    pub date: String,
    pub subject: String,
}

impl Envelope {
    fn missing() -> Self {
        Self {
            from: String::new(),
            to: String::new(),
            cc: String::new(),
            date: String::new(),
            subject: "(no envelope)".to_string(),
        }
    }

    fn of(envelope: &async_imap::imap_proto::types::Envelope<'_>) -> Self {
        Self {
            from: format_address_list(envelope.from.as_deref()),
            to: format_address_list(envelope.to.as_deref()),
            cc: format_address_list(envelope.cc.as_deref()),
            date: envelope
                .date
                .as_deref()
                .map(cow_to_string)
                .unwrap_or_default(),
            subject: envelope
                .subject
                .as_deref()
                .map(cow_to_string)
                .unwrap_or_else(|| "(no subject)".to_string()),
        }
    }
}

/// A message's flags, envelope and parts, before any of its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outline {
    pub envelope: Envelope,
    pub flags: Vec<String>,
    pub root: Node,
}

/// The outline a `(FLAGS ENVELOPE BODYSTRUCTURE)` fetch answered.
pub fn outline_of(fetch: &Fetch) -> Option<Outline> {
    fetch.bodystructure().map(|structure| Outline {
        envelope: fetch
            .envelope()
            .map_or_else(Envelope::missing, Envelope::of),
        flags: fetch.flags().map(|f| format!("{f:?}")).collect(),
        root: node_of(structure, ROOT),
    })
}

fn node_of(structure: &BodyStructure<'_>, section: &str) -> Node {
    let (common, single, children) = match structure {
        BodyStructure::Multipart { common, bodies, .. } => (
            common,
            None,
            bodies
                .iter()
                .enumerate()
                .map(|(i, body)| node_of(body, &child_path(section, i + 1)))
                .collect(),
        ),
        BodyStructure::Basic { common, other, .. }
        | BodyStructure::Text { common, other, .. }
        | BodyStructure::Message { common, other, .. } => (common, Some(other), Vec::new()),
    };
    Node {
        section: section.to_string(),
        mime_type: format!("{}/{}", common.ty.ty, common.ty.subtype).to_ascii_lowercase(),
        params: params_of(&common.ty.params),
        disposition: common
            .disposition
            .as_ref()
            .map(|d| (d.ty.to_ascii_lowercase(), params_of(&d.params))),
        encoding: single.map_or_else(
            || "7bit".to_string(),
            |s| encoding_name(&s.transfer_encoding),
        ),
        octets: single.map_or(0, |s| u64::from(s.octets)),
        children,
    }
}

fn params_of(params: &BodyParams<'_>) -> Vec<(String, String)> {
    params
        .iter()
        .flatten()
        .map(|(key, value)| (key.to_ascii_lowercase(), value.to_string()))
        .collect()
}

fn encoding_name(encoding: &ContentEncoding<'_>) -> String {
    match encoding {
        ContentEncoding::SevenBit => "7bit".to_string(),
        ContentEncoding::EightBit => "8bit".to_string(),
        ContentEncoding::Binary => "binary".to_string(),
        ContentEncoding::Base64 => "base64".to_string(),
        ContentEncoding::QuotedPrintable => "quoted-printable".to_string(),
        ContentEncoding::Other(other) => other.to_ascii_lowercase(),
    }
}

/// A file a message carries: an attachment, or an inline part that is not
/// text, such as an embedded image.
struct File<'a> {
    node: &'a Node,
    inline: bool,
}

impl File<'_> {
    /// The agent-facing listing entry; `part` is what `email.get_attachment`
    /// takes to open it.
    fn listing(&self) -> serde_json::Value {
        let size = self.node.decoded_size();
        let mut listing = serde_json::json!({
            "part": self.node.section,
            "filename": self.node.filename(),
            "mime_type": self.node.mime_type,
            "size": format_size(size),
            "size_bytes": size,
        });
        if self.inline {
            listing["inline"] = serde_json::Value::Bool(true);
        }
        listing
    }
}

/// Where a message's text and files are: its text/plain and text/html
/// parts, and its files, in order.
#[derive(Default)]
struct Layout<'a> {
    text: Vec<&'a Node>,
    html: Vec<&'a Node>,
    files: Vec<File<'a>>,
}

impl<'a> Layout<'a> {
    fn of(node: &'a Node) -> Self {
        let file = |inline| Self {
            files: vec![File { node, inline }],
            ..Self::default()
        };
        if node.is_attachment() {
            return file(false);
        }
        if node.is_multipart() {
            return node
                .children
                .iter()
                .map(Self::of)
                .fold(Self::default(), Self::merge);
        }
        match node.mime_type.as_str() {
            "text/plain" => Self {
                text: vec![node],
                ..Self::default()
            },
            "text/html" => Self {
                html: vec![node],
                ..Self::default()
            },
            _ if node.octets > 0 => file(true),
            _ => Self::default(),
        }
    }

    fn merge(mut self, other: Self) -> Self {
        self.text.extend(other.text);
        self.html.extend(other.html);
        self.files.extend(other.files);
        self
    }

    fn file(&self, part: &str) -> Result<&File<'a>, String> {
        self.files
            .iter()
            .find(|f| f.node.section == part)
            .ok_or_else(|| match self.files.is_empty() {
                true => format!("Part '{part}' not found — this message has no attachments"),
                false => format!(
                    "Part '{part}' not found — available parts: {}",
                    self.files
                        .iter()
                        .map(|f| format!("{} ({})", f.node.section, f.node.filename()))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            })
    }
}

/// A part's bytes as fetched, still transfer-encoded, and whether they are
/// all of it.
struct Fetched {
    data: Vec<u8>,
    complete: bool,
}

/// `$call` on a reading's source, run once more after [`Reading::recover`]
/// when it fails.
macro_rules! retried {
    ($reading:ident, $source:ident => $call:expr) => {{
        let $source = &mut *$reading.source;
        match $call.await {
            Err(failure) => {
                $reading.recover(failure).await?;
                let $source = &mut *$reading.source;
                $call.await
            }
            done => done,
        }
    }};
}

/// One call's reads of one message, with one reconnect to spend on a
/// connection that drops.
struct Reading<'a, S> {
    source: &'a mut S,
    folder: &'a str,
    uid: u32,
    limits: Limits,
    reconnected: bool,
}

impl<'a, S: MessageParts> Reading<'a, S> {
    fn new(source: &'a mut S, folder: &'a str, uid: u32, limits: Limits) -> Self {
        Self {
            source,
            folder,
            uid,
            limits,
            reconnected: false,
        }
    }

    /// A fresh connection with the folder reopened, when `failure` is the
    /// connection dropping or stalling the first time it does; else `failure`.
    async fn recover(&mut self, failure: EmailError) -> Result<(), EmailError> {
        if !failure.is_transient() || self.reconnected {
            return Err(failure);
        }
        self.reconnected = true;
        warn!(folder = %self.folder, uid = self.uid, error = %failure, "Email fetch interrupted, reconnecting once");
        self.source.reconnect().await?;
        self.source.open(self.folder).await
    }

    async fn outline(&mut self) -> Result<Option<Outline>, EmailError> {
        let (folder, uid) = (self.folder, self.uid);
        retried!(self, source => source.open(folder))?;
        retried!(self, source => source.outline(uid))
    }

    /// `node`'s bytes up to `most`, a chunk to a command, until the server
    /// answers short. The size a BODYSTRUCTURE gives is only trusted to say a
    /// part ended when `most` stops the read, since some servers state it
    /// short; a multipart's is not given at all.
    async fn fetch(&mut self, node: &Node, most: u64) -> Result<Fetched, EmailError> {
        let (uid, spec, chunk) = (self.uid, node.spec(), self.limits.chunk);
        let mut data = Vec::new();
        loop {
            let offset = data.len() as u64;
            if offset >= most {
                return Ok(Fetched {
                    complete: !node.is_multipart() && offset >= node.octets,
                    data,
                });
            }
            let len = chunk.min(most - offset);
            let got = retried!(self, source => source.chunk(uid, spec, offset, len))?;
            let ended = (got.len() as u64) < len;
            data.extend(got);
            if ended {
                return Ok(Fetched {
                    data,
                    complete: true,
                });
            }
        }
    }

    /// The text of `nodes`, joined, within the text limit; and whether the
    /// limit cut it short.
    async fn text(&mut self, nodes: &[&Node]) -> Result<(String, bool), EmailError> {
        let mut text = String::new();
        let mut left = self.limits.text;
        for node in nodes {
            if left == 0 {
                return Ok((text, true));
            }
            let fetched = self.fetch(node, left).await?;
            left -= fetched.data.len() as u64;
            let body = match fetched.complete {
                true => node.text(&fetched.data),
                false => node
                    .text(whole_prefix(&fetched.data, &node.encoding))
                    .trim_end_matches(char::REPLACEMENT_CHARACTER)
                    .to_string(),
            };
            text = join_bodies(text, body);
            if !fetched.complete {
                return Ok((text, true));
            }
        }
        Ok((text, false))
    }

    /// The message's text/plain body or, when it has none with any text, its
    /// HTML; whether the text limit cut it short; and whether it is HTML.
    async fn body(&mut self, layout: &Layout<'_>) -> Result<(String, bool, bool), EmailError> {
        match self.text(&layout.text).await? {
            (text, capped) if !text.trim().is_empty() || layout.html.is_empty() => {
                Ok((text, capped, false))
            }
            _ => {
                let (html, capped) = self.text(&layout.html).await?;
                Ok((html, capped, true))
            }
        }
    }

    /// Why this message could not be read, naming it by its sender, subject
    /// and date when they are known.
    fn failed(&self, envelope: Option<&Envelope>, cause: &EmailError) -> String {
        let named = envelope.map_or_else(
            || format!("email UID {} in {}", self.uid, self.folder),
            |e| {
                wrap_external_content(
                    &format!(
                        "the email from {} — \"{}\", sent {}",
                        e.from, e.subject, e.date
                    ),
                    "the email's sender, subject and date",
                )
                .wrapped_content
            },
        );
        let again = match cause.is_transient() && self.reconnected {
            true => " It was tried again on a fresh connection, which failed too; try again in a few minutes.",
            false => "",
        };
        format!("Couldn't open {named}: {}.{again}", cause.fenced())
    }

    async fn outlined(&mut self) -> Result<Outline, String> {
        match self.outline().await {
            Ok(Some(outline)) => Ok(outline),
            Ok(None) => Err(format!(
                "Message UID {} not found in {}",
                self.uid, self.folder
            )),
            Err(e) => Err(self.failed(None, &e)),
        }
    }
}

/// `data`, a part cut short, back to where its transfer encoding last ends
/// whole: a full base64 quantum, or else a full line.
fn whole_prefix<'d>(data: &'d [u8], encoding: &str) -> &'d [u8] {
    let end = match encoding {
        "base64" => data
            .iter()
            .enumerate()
            .filter(|(_, b)| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
            .skip(3)
            .step_by(4)
            .last()
            .map_or(0, |(i, _)| i + 1),
        _ => data
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(data.len(), |i| i + 1),
    };
    &data[..end]
}

/// `body` cut to its newest messages when it runs past `keep` characters:
/// it ends before the first older message quoted in it that would take it
/// past `keep`, keeping at least the newest. Also how many older messages
/// were left out.
fn newest_of_thread(body: &str, keep: usize) -> (String, usize) {
    let starts = quoted_starts(body);
    let fits = body.chars().count() <= keep;
    match starts.first() {
        Some(&first) if !fits => {
            let (cut, _) = starts
                .iter()
                .rev()
                .copied()
                .find(|&(_, chars)| chars <= keep)
                .unwrap_or(first);
            let left_out = starts.iter().filter(|(at, _)| *at >= cut).count();
            (body[..cut].trim_end().to_string(), left_out)
        }
        _ => (body.to_string(), 0),
    }
}

/// Where each older message quoted in `body` starts, as byte and character
/// offsets of the line that introduces it.
fn quoted_starts(body: &str) -> Vec<(usize, usize)> {
    let lines: Vec<(usize, usize, &str)> = body
        .split_inclusive('\n')
        .scan((0, 0), |(bytes, chars), line| {
            let start = (*bytes, *chars, line);
            *bytes += line.len();
            *chars += line.chars().count();
            Some(start)
        })
        .collect();
    lines
        .iter()
        .enumerate()
        .filter(|(i, (_, _, line))| opens_quote(line, lines.get(i + 1).map(|(_, _, next)| *next)))
        .map(|(_, (bytes, chars, _))| (*bytes, *chars))
        .collect()
}

/// Whether `line` introduces a quoted older message: an "On … wrote:"
/// attribution (wrapped onto `next` or not), an "Original Message" rule or
/// an Outlook separator, at any depth of quoting.
fn opens_quote(line: &str, next: Option<&str>) -> bool {
    let unquoted = |l: &str| {
        l.trim_start_matches(|c: char| c == '>' || c.is_whitespace())
            .trim_end()
            .to_string()
    };
    let line = unquoted(line);
    let wrote = |l: &str| l.ends_with("wrote:");
    (line.starts_with("On ") && (wrote(&line) || next.map(unquoted).is_some_and(|n| wrote(&n))))
        || line.eq_ignore_ascii_case("-----Original Message-----")
        || (line.len() >= 10 && line.chars().all(|c| c == '_'))
}

/// A message as `email.read` shows it.
#[derive(Debug)]
pub struct Opened {
    pub envelope: Envelope,
    pub flags: Vec<String>,
    pub body_text: String,
    pub body_markdown: String,
    pub attachments: Vec<serde_json::Value>,
    pub notes: Vec<String>,
}

/// Message `uid` in `folder`: its envelope and flags, its text/plain body
/// (or, with none, its HTML as markdown), and a listing of its files without
/// their bytes. A long thread is cut to its newest messages unless
/// `full_thread`.
pub async fn read<S: MessageParts>(
    source: &mut S,
    folder: &str,
    uid: u32,
    full_thread: bool,
    limits: Limits,
) -> Result<Opened, String> {
    let mut reading = Reading::new(source, folder, uid, limits);
    let outline = reading.outlined().await?;
    let layout = Layout::of(&outline.root);
    let (body, capped, from_html) = reading
        .body(&layout)
        .await
        .map_err(|e| reading.failed(Some(&outline.envelope), &e))?;
    let parts = match from_html {
        true => &layout.html,
        false => &layout.text,
    };
    let body = match from_html && !body.is_empty() {
        true => htmd::convert(&body).unwrap_or(body),
        false => body,
    };
    let (body, left_out) = match full_thread {
        true => (body, 0),
        false => newest_of_thread(&body, limits.thread),
    };
    let notes = [
        capped.then(|| {
            format!(
                "This email's text is {}; only the first {} of it were read.",
                format_size(parts.iter().map(|p| p.octets).sum()),
                format_size(limits.text)
            )
        }),
        (left_out > 0).then(|| {
            format!(
                "{left_out} older messages quoted in this thread were left out. Call email.read \
                 again with full_thread: true to read them."
            )
        }),
    ]
    .into_iter()
    .flatten()
    .collect();
    let body = truncate_body(&body);
    let (body_text, body_markdown) = match from_html {
        true => (String::new(), body),
        false => (body, String::new()),
    };
    Ok(Opened {
        attachments: layout.files.iter().map(File::listing).collect(),
        envelope: outline.envelope,
        flags: outline.flags,
        body_text,
        body_markdown,
        notes,
    })
}

/// A file of a message, decoded.
#[derive(Debug)]
pub struct Attachment {
    pub filename: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

impl<S: MessageParts> Reading<'_, S> {
    /// `node`'s file, fetched alone in chunks and decoded; none when it runs
    /// past `most` bytes encoded or decoded.
    async fn file(
        &mut self,
        node: &Node,
        most: u64,
        envelope: &Envelope,
    ) -> Result<Option<Attachment>, String> {
        let fetched = self
            .fetch(node, most * 78 / 57 + 4)
            .await
            .map_err(|e| self.failed(Some(envelope), &e))?;
        let data = node.bytes(&fetched.data);
        Ok(
            (fetched.complete && data.len() as u64 <= most).then(|| Attachment {
                filename: node.filename(),
                mime_type: node.mime_type.clone(),
                data,
            }),
        )
    }
}

/// The file `part` of message `uid` in `folder`, fetched alone, in chunks,
/// and only when it is within the size an agent can view.
pub async fn attachment<S: MessageParts>(
    source: &mut S,
    folder: &str,
    uid: u32,
    part: &str,
    limits: Limits,
) -> Result<Attachment, String> {
    let mut reading = Reading::new(source, folder, uid, limits);
    let outline = reading.outlined().await?;
    let layout = Layout::of(&outline.root);
    let node = layout.file(part)?.node;
    let over = |size: u64| {
        format!(
            "Attachment `{}` is {size} bytes, over the {MAX_VIEW_BYTES}-byte limit",
            node.filename()
        )
    };
    if !within_view_cap(node.decoded_size()) {
        return Err(over(node.decoded_size()));
    }
    reading
        .file(node, MAX_VIEW_BYTES, &outline.envelope)
        .await?
        .ok_or_else(|| over(node.decoded_size()))
}

/// A message as `email.forward` re-sends it.
#[derive(Debug)]
pub struct ToForward {
    pub envelope: Envelope,
    pub text: String,
    pub html: String,
    pub files: Vec<Attachment>,
}

/// Message `uid` in `folder` for forwarding: its text and HTML, and, when
/// `with_files`, each attachment (not the inline images), all fetched in
/// chunks. Its files must come to no more than `most_files` bytes, which is
/// checked before any is fetched.
pub async fn to_forward<S: MessageParts>(
    source: &mut S,
    folder: &str,
    uid: u32,
    with_files: bool,
    most_files: u64,
    limits: Limits,
) -> Result<ToForward, String> {
    let mut reading = Reading::new(source, folder, uid, limits);
    let outline = reading.outlined().await?;
    let layout = Layout::of(&outline.root);
    let nodes: Vec<&Node> = layout
        .files
        .iter()
        .filter(|f| with_files && !f.inline)
        .map(|f| f.node)
        .collect();
    let size: u64 = nodes.iter().map(|n| n.decoded_size()).sum();
    if size > most_files {
        return Err(format!(
            "Total attachment size ({}) exceeds the {} MB limit — set include_attachments=false to forward without attachments",
            format_size(size),
            most_files / (1024 * 1024),
        ));
    }
    let failed =
        |reading: &Reading<'_, S>, e: EmailError| reading.failed(Some(&outline.envelope), &e);
    let (text, text_cut) = reading
        .text(&layout.text)
        .await
        .map_err(|e| failed(&reading, e))?;
    let (html, html_cut) = reading
        .text(&layout.html)
        .await
        .map_err(|e| failed(&reading, e))?;
    let mut files = Vec::with_capacity(nodes.len());
    let mut left = most_files;
    for node in nodes {
        let file = reading
            .file(node, left, &outline.envelope)
            .await?
            .ok_or_else(|| {
                format!(
                    "Total attachment size exceeds the {} MB limit — set include_attachments=false to forward without attachments",
                    most_files / (1024 * 1024)
                )
            })?;
        left -= file.data.len() as u64;
        files.push(file);
    }
    Ok(ToForward {
        text: cut_note(
            text,
            text_cut,
            "\n\n[The rest of this email's text was too long to forward.]",
        ),
        html: cut_note(
            html,
            html_cut,
            "<p>[The rest of this email's text was too long to forward.]</p>",
        ),
        envelope: outline.envelope,
        files,
    })
}

/// `body` followed by `note` when it was `cut` short.
fn cut_note(body: String, cut: bool, note: &str) -> String {
    match cut {
        true => body + note,
        false => body,
    }
}

/// An IMAP server in memory holding one synthetic message, answering
/// BODYSTRUCTURE and partial fetches from its raw bytes, recording each
/// command, and dropping the connection on the fetches it is told to.
#[cfg(test)]
pub(super) mod fake {
    use async_trait::async_trait;
    use mailparse::{MailHeaderMap, ParsedMail};

    use super::*;

    pub const UID: u32 = 7;
    pub const FOLDER: &str = "INBOX";

    #[derive(Debug, Default)]
    pub struct FakeMail {
        pub raw: Vec<u8>,
        pub commands: Vec<String>,
        /// The partial fetches (counted from 1) that lose the connection.
        pub drops: Vec<usize>,
        pub reconnects: usize,
        fetches: usize,
        connected: bool,
        open: bool,
    }

    impl FakeMail {
        pub fn new(raw: impl Into<Vec<u8>>) -> Self {
            Self {
                raw: raw.into(),
                connected: true,
                ..Self::default()
            }
        }

        pub fn dropping(raw: impl Into<Vec<u8>>, drops: &[usize]) -> Self {
            Self {
                drops: drops.to_vec(),
                ..Self::new(raw)
            }
        }

        /// The sections the partial fetches asked for.
        pub fn fetched(&self) -> Vec<String> {
            self.commands
                .iter()
                .filter_map(|c| c.strip_prefix("FETCH ")?.split('<').next())
                .map(str::to_string)
                .collect()
        }

        fn ready(&self) -> Result<(), EmailError> {
            match (self.connected, self.open) {
                (false, _) => Err(EmailError::SessionExpired {
                    account: "test".to_string(),
                }),
                (true, false) => Err(EmailError::Imap("no folder is open".to_string())),
                (true, true) => Ok(()),
            }
        }
    }

    fn encoding(mail: &ParsedMail) -> String {
        mail.headers
            .get_first_value("Content-Transfer-Encoding")
            .map_or_else(|| "7bit".to_string(), |e| e.trim().to_ascii_lowercase())
    }

    fn encoded(mail: &ParsedMail) -> Vec<u8> {
        if mail.ctype.mimetype.starts_with("multipart/") {
            let raw = mail.raw_bytes;
            let body = raw
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map_or(0, |i| i + 4);
            return raw[body..].to_vec();
        }
        match mail.get_body_encoded() {
            mailparse::body::Body::Base64(b) | mailparse::body::Body::QuotedPrintable(b) => {
                b.get_raw().to_vec()
            }
            mailparse::body::Body::SevenBit(b) | mailparse::body::Body::EightBit(b) => {
                b.get_raw().to_vec()
            }
            mailparse::body::Body::Binary(b) => b.get_raw().to_vec(),
        }
    }

    fn node(mail: &ParsedMail, section: &str) -> Node {
        let disposition = mail.get_content_disposition();
        let multipart = mail.ctype.mimetype.starts_with("multipart/");
        Node {
            section: section.to_string(),
            mime_type: mail.ctype.mimetype.clone(),
            params: mail
                .ctype
                .params
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            disposition: mail
                .headers
                .get_first_value("Content-Disposition")
                .map(|_| {
                    let kind = match disposition.disposition {
                        mailparse::DispositionType::Attachment => "attachment".to_string(),
                        mailparse::DispositionType::Inline => "inline".to_string(),
                        _ => "other".to_string(),
                    };
                    let params = disposition.params.clone().into_iter().collect();
                    (kind, params)
                }),
            encoding: encoding(mail),
            octets: match multipart {
                true => 0,
                false => encoded(mail).len() as u64,
            },
            children: mail
                .subparts
                .iter()
                .enumerate()
                .map(|(i, sub)| node(sub, &child_path(section, i + 1)))
                .collect(),
        }
    }

    fn part<'m>(mail: &'m ParsedMail<'m>, section: &str) -> Option<&'m ParsedMail<'m>> {
        match section {
            "TEXT" => Some(mail),
            _ => section.split('.').try_fold(mail, |at, index| {
                at.subparts
                    .get(index.parse::<usize>().ok()?.checked_sub(1)?)
            }),
        }
    }

    #[async_trait]
    impl MessageParts for FakeMail {
        async fn open(&mut self, folder: &str) -> Result<(), EmailError> {
            self.commands.push(format!("EXAMINE {folder}"));
            match self.connected {
                true => {
                    self.open = folder == FOLDER;
                    Ok(())
                }
                false => self.ready(),
            }
        }

        async fn outline(&mut self, uid: u32) -> Result<Option<Outline>, EmailError> {
            self.commands.push(format!("OUTLINE {uid}"));
            self.ready()?;
            let mail = mailparse::parse_mail(&self.raw).unwrap();
            let header = |name: &str| mail.headers.get_first_value(name).unwrap_or_default();
            Ok((uid == UID).then(|| Outline {
                envelope: Envelope {
                    from: header("From"),
                    to: header("To"),
                    cc: header("Cc"),
                    date: header("Date"),
                    subject: header("Subject"),
                },
                flags: vec!["Seen".to_string()],
                root: node(&mail, ROOT),
            }))
        }

        async fn chunk(
            &mut self,
            uid: u32,
            section: &str,
            offset: u64,
            len: u64,
        ) -> Result<Vec<u8>, EmailError> {
            self.commands
                .push(format!("FETCH {section}<{offset}.{len}>"));
            self.ready()?;
            self.fetches += 1;
            if self.drops.contains(&self.fetches) {
                self.connected = false;
                self.open = false;
                return Err(EmailError::Disconnected {
                    operation: "FETCH".to_string(),
                    detail: "Connection reset by peer (os error 54)".to_string(),
                });
            }
            let mail = mailparse::parse_mail(&self.raw).unwrap();
            Ok(part(&mail, section)
                .filter(|_| uid == UID)
                .map(encoded)
                .unwrap_or_default()
                .into_iter()
                .skip(offset as usize)
                .take(len as usize)
                .collect())
        }

        async fn reconnect(&mut self) -> Result<(), EmailError> {
            self.commands.push("RECONNECT".to_string());
            self.reconnects += 1;
            self.connected = true;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;

    use super::fake::{FakeMail, FOLDER, UID};
    use super::*;

    const SMALL: Limits = Limits {
        chunk: 64,
        text: 4096,
        thread: 400,
    };

    fn b64(data: &[u8]) -> String {
        let encoded = base64::engine::general_purpose::STANDARD.encode(data);
        encoded
            .as_bytes()
            .chunks(76)
            .map(|line| String::from_utf8_lossy(line).into_owned())
            .collect::<Vec<_>>()
            .join("\r\n")
    }

    fn headers(content_type: &str) -> String {
        format!(
            "From: Sender <sender@example.test>\r\nTo: me@example.test\r\n\
             Subject: Quarterly plans\r\nDate: Mon, 21 Dec 2026 10:47:00 +0000\r\n\
             MIME-Version: 1.0\r\nContent-Type: {content_type}\r\n\r\n"
        )
    }

    fn image(i: usize) -> Vec<u8> {
        (0..3000).map(|n| ((n * 31 + i * 7) % 251) as u8).collect()
    }

    /// A long thread with 28 inline images: multipart/related holding a
    /// multipart/alternative and the images.
    fn many_images() -> String {
        let images: String = (1..=28)
            .map(|i| {
                format!(
                    "--rel\r\nContent-Type: image/png; name=\"image{i:02}.png\"\r\n\
                     Content-Transfer-Encoding: base64\r\nContent-ID: <img{i}>\r\n\
                     Content-Disposition: inline; filename=\"image{i:02}.png\"\r\n\r\n{}\r\n",
                    b64(&image(i))
                )
            })
            .collect();
        format!(
            "{}--rel\r\nContent-Type: multipart/alternative; boundary=\"alt\"\r\n\r\n\
             --alt\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nSee the charts below.\r\n\
             --alt\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>See the charts below.</p>\r\n\
             --alt--\r\n{images}--rel--\r\n",
            headers("multipart/related; boundary=\"rel\"")
        )
    }

    async fn read_of(fake: &mut FakeMail, limits: Limits) -> Result<Opened, String> {
        read(fake, FOLDER, UID, false, limits).await
    }

    #[tokio::test]
    async fn a_message_with_many_inline_images_is_read_without_fetching_one() {
        let mut fake = FakeMail::new(many_images());
        let opened = read_of(&mut fake, Limits::default()).await.unwrap();
        assert_eq!(opened.body_text.trim_end(), "See the charts below.");
        assert!(opened.body_markdown.is_empty());
        assert_eq!(fake.fetched(), vec!["1.1"], "only the text part");
        assert_eq!(opened.attachments.len(), 28);
        let first = &opened.attachments[0];
        assert_eq!(
            (
                &first["part"],
                &first["filename"],
                &first["mime_type"],
                &first["inline"]
            ),
            (
                &serde_json::json!("2"),
                &serde_json::json!("image01.png"),
                &serde_json::json!("image/png"),
                &serde_json::json!(true)
            )
        );
        let size = first["size_bytes"].as_u64().unwrap();
        assert!(size.abs_diff(3000) < 30, "about the decoded size: {size}");
        assert_eq!(opened.attachments[27]["part"], "29");
        assert_eq!(opened.envelope.subject, "Quarterly plans");
        assert!(opened.notes.is_empty());
    }

    #[tokio::test]
    async fn one_image_is_fetched_alone_in_chunks_and_decoded() {
        let mut fake = FakeMail::new(many_images());
        let file = attachment(&mut fake, FOLDER, UID, "13", SMALL)
            .await
            .unwrap();
        assert_eq!(file.filename, "image12.png");
        assert_eq!(file.mime_type, "image/png");
        assert_eq!(file.data, image(12));
        let fetched = fake.fetched();
        assert!(fetched.len() > 1, "chunked: {fetched:?}");
        assert!(fetched.iter().all(|s| s == "13"), "{fetched:?}");
    }

    #[tokio::test]
    async fn a_part_that_is_not_a_file_names_the_files_there_are() {
        let raw = format!(
            "{}--b\r\nContent-Type: text/plain\r\n\r\nBody\r\n\
             --b\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"a.pdf\"\r\n\r\npdf\r\n\
             --b--\r\n",
            headers("multipart/mixed; boundary=\"b\"")
        );
        let err = attachment(&mut FakeMail::new(raw), FOLDER, UID, "1", SMALL)
            .await
            .unwrap_err();
        assert!(err.contains("available parts: 2 (a.pdf)"), "{err}");
        let plain = format!("{}Just text", headers("text/plain"));
        let err = attachment(&mut FakeMail::new(plain), FOLDER, UID, "1", SMALL)
            .await
            .unwrap_err();
        assert!(err.contains("no attachments"), "{err}");
    }

    #[tokio::test]
    async fn html_only_mail_is_read_as_markdown() {
        let raw = format!(
            "{}<h1>Hello</h1><p>World, from <b>HTML</b>.</p>",
            headers("text/html; charset=utf-8")
        );
        let mut fake = FakeMail::new(raw);
        let opened = read_of(&mut fake, Limits::default()).await.unwrap();
        assert!(opened.body_text.is_empty());
        assert!(opened.body_markdown.contains("# Hello"), "{opened:?}");
        assert!(opened.body_markdown.contains("**HTML**"), "{opened:?}");
        assert_eq!(fake.fetched(), vec!["TEXT"]);
        assert!(opened.attachments.is_empty());
    }

    #[tokio::test]
    async fn nested_alternative_inside_related_inside_mixed_is_addressed_by_imap_part() {
        let raw = format!(
            "{}--mix\r\nContent-Type: multipart/related; boundary=\"rel\"\r\n\r\n\
             --rel\r\nContent-Type: multipart/alternative; boundary=\"alt\"\r\n\r\n\
             --alt\r\nContent-Type: text/plain; charset=iso-8859-1\r\n\
             Content-Transfer-Encoding: quoted-printable\r\n\r\nCaf=E9 at noon.\r\n\
             --alt\r\nContent-Type: text/html\r\n\r\n<p>Caf&eacute; at noon.</p>\r\n\
             --alt--\r\n\
             --rel\r\nContent-Type: image/gif; name=\"map.gif\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n\
             --rel--\r\n\
             --mix\r\nContent-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\n\
             Content-Disposition: attachment; filename*=UTF-8''%E2%82%AC%20menu.pdf\r\n\r\n{}\r\n\
             --mix--\r\n",
            headers("multipart/mixed; boundary=\"mix\""),
            b64(b"GIF89a-map"),
            b64(b"%PDF-menu")
        );
        let mut fake = FakeMail::new(raw);
        let opened = read_of(&mut fake, Limits::default()).await.unwrap();
        assert_eq!(opened.body_text.trim_end(), "Café at noon.");
        assert_eq!(fake.fetched(), vec!["1.1.1"]);
        let listed: Vec<(&str, &str, Option<bool>)> = opened
            .attachments
            .iter()
            .map(|a| {
                (
                    a["part"].as_str().unwrap(),
                    a["filename"].as_str().unwrap(),
                    a["inline"].as_bool(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            vec![("1.2", "map.gif", Some(true)), ("2", "€ menu.pdf", None)]
        );
        let pdf = attachment(&mut fake, FOLDER, UID, "2", Limits::default())
            .await
            .unwrap();
        assert_eq!(pdf.data, b"%PDF-menu");
    }

    fn long_plain(chars: usize) -> (String, String) {
        let body: String = (0..chars / 40)
            .map(|i| format!("Line {i:05} of the quarterly plan text.\r\n"))
            .collect();
        (format!("{}{body}", headers("text/plain")), body)
    }

    #[tokio::test]
    async fn a_connection_reset_mid_fetch_reconnects_once_and_carries_on() {
        let (raw, body) = long_plain(2000);
        let mut fake = FakeMail::dropping(raw, &[3]);
        let opened = read_of(&mut fake, SMALL).await.unwrap();
        assert_eq!(opened.body_text, body);
        assert_eq!(fake.reconnects, 1);
        let reconnect = fake.commands.iter().position(|c| c == "RECONNECT").unwrap();
        assert_eq!(fake.commands[reconnect + 1], format!("EXAMINE {FOLDER}"));
        assert_eq!(fake.commands[reconnect - 1], fake.commands[reconnect + 2]);
    }

    #[tokio::test]
    async fn a_second_drop_is_a_plain_error_naming_the_email() {
        let (raw, _) = long_plain(2000);
        let mut fake = FakeMail::dropping(raw, &[2, 4]);
        let err = read_of(&mut fake, SMALL).await.unwrap_err();
        assert_eq!(fake.reconnects, 1, "one reconnect only");
        for said in [
            "Couldn't open",
            "Sender <sender@example.test>",
            "Quarterly plans",
            "Mon, 21 Dec 2026 10:47:00 +0000",
            "connection to the mail server dropped",
            "tried again on a fresh connection",
        ] {
            assert!(err.contains(said), "{said}: {err}");
        }
    }

    #[tokio::test]
    async fn a_blank_text_part_gives_way_to_the_html() {
        let raw = format!(
            "{}--alt\r\nContent-Type: text/plain\r\n\r\n \r\n\
             --alt\r\nContent-Type: text/html\r\n\r\n<p>Spring sale</p>\r\n\
             --alt--\r\n",
            headers("multipart/alternative; boundary=\"alt\"")
        );
        let mut fake = FakeMail::new(raw);
        let opened = read_of(&mut fake, Limits::default()).await.unwrap();
        assert!(opened.body_text.is_empty());
        assert_eq!(opened.body_markdown.trim(), "Spring sale");
        assert_eq!(fake.fetched(), vec!["1", "2"]);
    }

    #[tokio::test]
    async fn an_attached_multipart_is_fetched_to_its_end() {
        let raw = format!(
            "{}--outer\r\nContent-Type: text/plain\r\n\r\nBody\r\n\
             --outer\r\nContent-Type: multipart/mixed; boundary=\"inner\"\r\n\
             Content-Disposition: attachment; filename=\"bundle\"\r\n\r\n\
             --inner\r\nContent-Type: text/plain\r\n\r\nhidden inside the bundle\r\n\
             --inner--\r\n\
             --outer--\r\n",
            headers("multipart/mixed; boundary=\"outer\"")
        );
        let mut fake = FakeMail::new(raw);
        let opened = read_of(&mut fake, SMALL).await.unwrap();
        assert_eq!(opened.attachments[0]["part"], "2");
        assert_eq!(opened.attachments[0]["filename"], "bundle");
        let bundle = attachment(&mut fake, FOLDER, UID, "2", SMALL)
            .await
            .unwrap();
        assert!(
            String::from_utf8_lossy(&bundle.data).contains("hidden inside the bundle"),
            "{bundle:?}"
        );
    }

    #[tokio::test]
    async fn a_missing_message_says_so() {
        let mut fake = FakeMail::new(format!("{}x", headers("text/plain")));
        let err = read(&mut fake, FOLDER, UID + 1, false, SMALL)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            format!("Message UID {} not found in {FOLDER}", UID + 1)
        );
    }

    #[tokio::test]
    async fn text_past_the_cap_is_cut_on_a_whole_quantum_with_a_note() {
        let text: String = (0..400).map(|i| format!("Été line {i:04}.\n")).collect();
        let raw = format!(
            "{}{}",
            headers("text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64"),
            b64(text.as_bytes())
        );
        let mut fake = FakeMail::new(raw);
        let opened = read_of(&mut fake, SMALL).await.unwrap();
        assert!(text.starts_with(opened.body_text.as_str()));
        assert!(opened.body_text.len() > 2000, "{}", opened.body_text.len());
        assert!(!opened.body_text.contains('\u{fffd}'), "decoded cleanly");
        assert_eq!(opened.notes.len(), 1, "{:?}", opened.notes);
        assert!(
            opened.notes[0].contains("only the first 4 KB"),
            "{:?}",
            opened.notes
        );
    }

    fn thread(replies: usize) -> String {
        (0..replies)
            .map(|i| {
                let depth = ">".repeat(i);
                let quote = |line: &str| match i {
                    0 => line.to_string(),
                    _ => format!("{depth} {line}"),
                };
                format!(
                    "{}\n{}\n{}\n\n",
                    quote(&format!("Reply number {i} with its own news to share.")),
                    quote(&format!(
                        "On Mon, 21 Dec 2026 at 0{}:00, Person {} <p{}@example.test>",
                        i % 10,
                        i + 1,
                        i + 1
                    )),
                    quote("wrote:"),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn a_long_quoted_thread_keeps_its_newest_messages_with_a_way_to_the_rest() {
        let body = thread(12);
        let raw = format!("{}{body}", headers("text/plain"));
        let mut fake = FakeMail::new(raw.clone());
        let opened = read_of(&mut fake, SMALL).await.unwrap();
        assert!(opened.body_text.starts_with("Reply number 0"));
        assert!(opened.body_text.chars().count() <= SMALL.thread);
        assert!(!opened.body_text.contains("Reply number 11"));
        assert_eq!(opened.notes.len(), 1, "{:?}", opened.notes);
        assert!(opened.notes[0].contains("full_thread: true"));
        let full = read(&mut FakeMail::new(raw), FOLDER, UID, true, SMALL)
            .await
            .unwrap();
        assert!(full.body_text.contains("Reply number 11"));
        assert!(full.notes.is_empty());
    }

    #[test]
    fn a_short_thread_or_one_without_quotes_is_left_whole() {
        let short = thread(2);
        assert_eq!(newest_of_thread(&short, 10_000), (short.clone(), 0));
        let unquoted = "word ".repeat(500);
        assert_eq!(newest_of_thread(&unquoted, 100), (unquoted.clone(), 0));
    }

    #[test]
    fn the_newest_message_is_kept_even_past_the_limit() {
        let body = format!(
            "{}\nOn Sun, 20 Dec 2026, A <a@example.test> wrote:\n> older\n",
            "new ".repeat(100)
        );
        let (kept, left_out) = newest_of_thread(&body, 50);
        assert_eq!(kept, "new ".repeat(100).trim_end());
        assert_eq!(left_out, 1);
    }

    #[test]
    fn quoted_messages_start_at_attributions_rules_and_separators() {
        let body = "Top\nOn Mon, A <a@x.test> wrote:\n> a\n> On Sun, B <b@x.test>\n> wrote:\n\
                    >> b\n-----Original Message-----\nFrom: C\n________________________________\nFrom: D\n";
        assert_eq!(quoted_starts(body).len(), 4, "{:?}", quoted_starts(body));
    }

    #[test]
    fn a_cut_part_ends_where_its_encoding_ends_whole() {
        assert_eq!(
            whole_prefix(b"QUJD\r\nREVG\r\nR0", "base64"),
            b"QUJD\r\nREVG"
        );
        assert_eq!(whole_prefix(b"QUJ", "base64"), b"");
        assert_eq!(
            whole_prefix(b"line one=\r\nline tw", "quoted-printable"),
            b"line one=\r\n"
        );
        assert_eq!(whole_prefix(b"no break", "7bit"), b"no break");
    }

    #[test]
    fn a_files_size_is_its_decoded_size() {
        let node = |encoding: &str| Node {
            section: "2".into(),
            mime_type: "image/png".into(),
            params: Vec::new(),
            disposition: None,
            encoding: encoding.into(),
            octets: 78_000,
            children: Vec::new(),
        };
        assert_eq!(node("base64").decoded_size(), 57_000);
        assert_eq!(node("7bit").decoded_size(), 78_000);
    }

    #[test]
    fn a_header_rebuilt_from_its_structure_keeps_quotes_and_lines_in_place() {
        let node = Node {
            section: "2".into(),
            mime_type: "application/pdf".into(),
            params: vec![("name".into(), "a \"b\"\r\nX-Evil: 1.pdf".into())],
            disposition: Some((
                "attachment".into(),
                vec![("filename*".into(), "UTF-8''%E2%82%AC.pdf".into())],
            )),
            encoding: "base64".into(),
            octets: 0,
            children: Vec::new(),
        };
        let header = node.mime_header();
        assert_eq!(header.matches("\r\n").count(), 4, "{header}");
        assert!(!header.contains("\r\nX-Evil"), "{header}");
        assert_eq!(node.filename(), "€.pdf");
    }

    #[test]
    fn a_fetched_bodystructure_becomes_an_outline_by_imap_part() {
        let line = b"* 1 FETCH (UID 7 FLAGS (\\Seen) BODYSTRUCTURE (((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 12 1 NIL NIL NIL)(\"TEXT\" \"HTML\" (\"CHARSET\" \"UTF-8\") NIL NIL \"QUOTED-PRINTABLE\" 40 2 NIL NIL NIL) \"ALTERNATIVE\" (\"BOUNDARY\" \"alt\") NIL NIL)(\"IMAGE\" \"PNG\" (\"NAME\" \"chart.png\") \"<c1>\" NIL \"BASE64\" 7800 NIL (\"INLINE\" (\"FILENAME\" \"chart.png\")) NIL) \"RELATED\" (\"BOUNDARY\" \"rel\") NIL NIL))\r\n";
        let (_, response) = async_imap::imap_proto::parser::parse_response(line).unwrap();
        let async_imap::imap_proto::Response::Fetch(_, attributes) = response else {
            panic!("not a fetch: {response:?}");
        };
        let structure = attributes
            .iter()
            .find_map(|a| match a {
                async_imap::imap_proto::AttributeValue::BodyStructure(s) => Some(s),
                _ => None,
            })
            .unwrap();
        let root = node_of(structure, ROOT);
        assert_eq!(root.mime_type, "multipart/related");
        assert_eq!(root.spec(), "TEXT");
        let alternative = &root.children[0];
        assert_eq!(alternative.section, "1");
        assert_eq!(
            (
                alternative.children[1].section.as_str(),
                alternative.children[1].encoding.as_str()
            ),
            ("1.2", "quoted-printable")
        );
        let image = &root.children[1];
        assert_eq!(image.section, "2");
        assert_eq!(image.octets, 7800);
        assert_eq!(
            image.disposition,
            Some((
                "inline".into(),
                vec![("filename".into(), "chart.png".into())]
            ))
        );
        let layout = Layout::of(&root);
        assert_eq!(layout.text.len(), 1);
        assert_eq!(layout.files[0].listing()["filename"], "chart.png");
        assert_eq!(layout.files[0].listing()["size_bytes"], 5700);
    }

    const MB: u64 = 1024 * 1024;

    /// A multipart/mixed message of `text/plain`, and the parts given.
    fn mixed(parts: &str) -> String {
        format!(
            "{}--b\r\nContent-Type: text/plain\r\n\r\nBody\r\n{parts}--b--\r\n",
            headers("multipart/mixed; boundary=\"b\"")
        )
    }

    /// The (filename, type, inline) of each file `email.read` lists.
    async fn listed(raw: String) -> Vec<(String, String, bool)> {
        read_of(&mut FakeMail::new(raw), Limits::default())
            .await
            .unwrap()
            .attachments
            .iter()
            .map(|a| {
                (
                    a["filename"].as_str().unwrap().to_string(),
                    a["mime_type"].as_str().unwrap().to_string(),
                    a["inline"].as_bool().unwrap_or(false),
                )
            })
            .collect()
    }

    fn entry(name: &str, kind: &str, inline: bool) -> (String, String, bool) {
        (name.to_string(), kind.to_string(), inline)
    }

    #[tokio::test]
    async fn attachments_are_listed_and_inline_images_marked() {
        let raw = mixed(
            "--b\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"doc.pdf\"\r\n\r\npdf_data\r\n\
             --b\r\nContent-Type: image/png; name=\"logo.png\"\r\n\r\npng_data\r\n",
        );
        assert_eq!(
            listed(raw).await,
            vec![
                entry("doc.pdf", "application/pdf", false),
                entry("logo.png", "image/png", true)
            ]
        );
    }

    #[tokio::test]
    async fn a_single_part_attachment_is_the_message_itself() {
        let raw = format!(
            "{}pdf",
            headers("application/pdf\r\nContent-Disposition: attachment; filename=\"only.pdf\"")
        );
        assert_eq!(
            listed(raw).await,
            vec![entry("only.pdf", "application/pdf", false)]
        );
    }

    #[tokio::test]
    async fn an_empty_attachment_is_listed_but_an_empty_inline_part_is_not() {
        let raw = mixed(
            "--b\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=\"empty.txt\"\r\n\r\n\
             --b\r\nContent-Type: image/png\r\n\r\n",
        );
        assert_eq!(
            listed(raw).await,
            vec![entry("empty.txt", "text/plain", false)]
        );
    }

    #[tokio::test]
    async fn a_files_name_comes_from_the_disposition_then_the_type_then_a_fallback() {
        let name = async |disposition: &str, kind: &str| {
            let raw = mixed(&format!(
                "--b\r\nContent-Type: {kind}\r\nContent-Disposition: {disposition}\r\n\r\ndata\r\n"
            ));
            listed(raw).await.remove(0).0
        };
        let pdf = "application/pdf";
        assert_eq!(
            name(
                "attachment; filename=\"disp.pdf\"",
                "application/pdf; name=\"ct.pdf\""
            )
            .await,
            "disp.pdf"
        );
        assert_eq!(
            name("attachment", "application/pdf; name=\"ct.pdf\"").await,
            "ct.pdf"
        );
        assert_eq!(name("attachment", pdf).await, "unnamed");
        let given = |filename: &str| Node {
            section: "2".into(),
            mime_type: "application/pdf".into(),
            params: Vec::new(),
            disposition: Some((
                "attachment".into(),
                vec![("filename".into(), filename.into())],
            )),
            encoding: "base64".into(),
            octets: 0,
            children: Vec::new(),
        };
        assert_eq!(given("Q1; final.pdf").filename(), "Q1; final.pdf");
        assert_eq!(given("a \"b\"; c.pdf").filename(), "a \"b\"; c.pdf");
        assert_eq!(
            name("attachment; filename*=UTF-8''%E2%82%AC%20rates.pdf", pdf).await,
            "€ rates.pdf"
        );
        assert_eq!(
            name("attachment; filename=\"=?UTF-8?B?w6l0w6kucGRm?=\"", pdf).await,
            "été.pdf"
        );
    }

    #[tokio::test]
    async fn a_base64_attachment_decodes_to_its_original_bytes() {
        let raw = mixed(
            "--b\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\n\
             Content-Disposition: attachment; filename=\"blob.bin\"\r\n\r\nAAEC/w==\r\n",
        );
        let file = attachment(&mut FakeMail::new(raw), FOLDER, UID, "2", SMALL)
            .await
            .unwrap();
        assert_eq!(file.data, vec![0x00, 0x01, 0x02, 0xff]);
    }

    #[tokio::test]
    async fn text_in_other_charsets_and_encodings_decodes_across_chunk_boundaries() {
        let latin1 = "Caf=E9 cr=E8me br=FBl=E9e =E0 la carte, r=E9sum=E9 du plan. ".repeat(12);
        let raw = format!(
            "{}{latin1}",
            headers(
                "text/plain; charset=iso-8859-1\r\nContent-Transfer-Encoding: quoted-printable"
            )
        );
        let opened = read_of(&mut FakeMail::new(raw), SMALL).await.unwrap();
        assert!(
            opened
                .body_text
                .starts_with("Café crème brûlée à la carte, résumé du plan."),
            "{}",
            opened.body_text
        );
        assert!(!opened.body_text.contains('\u{fffd}'));
        let words = "Çà et là, œuvres d'été. ".repeat(60);
        let raw = format!(
            "{}{}",
            headers("text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64"),
            b64(words.as_bytes())
        );
        let mut fake = FakeMail::new(raw);
        let opened = read_of(&mut fake, SMALL).await.unwrap();
        assert_eq!(opened.body_text, words);
        assert!(fake.fetched().len() > 2, "chunked: {:?}", fake.fetched());
    }

    fn with_files() -> String {
        format!(
            "{}--b\r\nContent-Type: multipart/alternative; boundary=\"alt\"\r\n\r\n\
             --alt\r\nContent-Type: text/plain\r\n\r\nPlain body\r\n\
             --alt\r\nContent-Type: text/html\r\n\r\n<p>Html body</p>\r\n--alt--\r\n\
             --b\r\nContent-Type: application/pdf; name=\"plan.pdf\"\r\n\
             Content-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"plan.pdf\"\r\n\r\n{}\r\n\
             --b\r\nContent-Type: image/png\r\nContent-Transfer-Encoding: base64\r\n\
             Content-Disposition: inline; filename=\"logo.png\"\r\n\r\n{}\r\n--b--\r\n",
            headers("multipart/mixed; boundary=\"b\""),
            b64(&image(1)),
            b64(&image(2))
        )
    }

    async fn forwarded(
        fake: &mut FakeMail,
        with_files: bool,
        most: u64,
    ) -> Result<ToForward, String> {
        to_forward(fake, FOLDER, UID, with_files, most, SMALL).await
    }

    #[tokio::test]
    async fn a_forward_fetches_the_text_and_each_attachment_in_chunks() {
        let mut fake = FakeMail::new(with_files());
        let sent = forwarded(&mut fake, true, 25 * MB).await.unwrap();
        assert_eq!(sent.text.trim_end(), "Plain body");
        assert_eq!(sent.html.trim_end(), "<p>Html body</p>");
        assert_eq!(sent.envelope.subject, "Quarterly plans");
        assert_eq!(sent.files.len(), 1, "the inline image is not re-attached");
        assert_eq!(sent.files[0].filename, "plan.pdf");
        assert_eq!(sent.files[0].data, image(1));
        let fetched = fake.fetched();
        assert!(
            !fetched.contains(&"TEXT".to_string()),
            "never the whole message: {fetched:?}"
        );
        assert!(
            fetched.iter().filter(|s| *s == "2").count() > 1,
            "the attachment is chunked: {fetched:?}"
        );
        assert!(!fetched.contains(&"3".to_string()), "{fetched:?}");
    }

    #[tokio::test]
    async fn a_forward_without_attachments_fetches_none() {
        let mut fake = FakeMail::new(with_files());
        let sent = forwarded(&mut fake, false, 25 * MB).await.unwrap();
        assert!(sent.files.is_empty());
        assert_eq!(fake.fetched(), vec!["1.1", "1.2"]);
    }

    #[tokio::test]
    async fn attachments_over_the_forward_limit_are_refused_before_any_is_fetched() {
        let mut fake = FakeMail::new(with_files());
        let err = forwarded(&mut fake, true, 1000).await.unwrap_err();
        assert!(err.contains("exceeds the"), "{err}");
        assert!(err.contains("include_attachments=false"), "{err}");
        assert!(fake.fetched().is_empty(), "{:?}", fake.fetched());
    }

    #[tokio::test]
    async fn a_connection_reset_while_fetching_an_attachment_to_forward_carries_on() {
        let mut fake = FakeMail::dropping(with_files(), &[4]);
        let sent = forwarded(&mut fake, true, 25 * MB).await.unwrap();
        assert_eq!(sent.files[0].data, image(1));
        assert_eq!(fake.reconnects, 1);
    }

    #[tokio::test]
    async fn a_forward_of_text_past_the_cap_says_so() {
        let (raw, _) = long_plain(20_000);
        let sent = forwarded(&mut FakeMail::new(raw), true, 25 * MB)
            .await
            .unwrap();
        assert!(
            sent.text.ends_with("too long to forward.]"),
            "{}",
            &sent.text[sent.text.len() - 80..]
        );
    }

    #[tokio::test]
    async fn a_part_the_server_states_too_short_is_still_read_to_its_end() {
        let (raw, body) = long_plain(600);
        let mut fake = FakeMail::new(raw);
        let node = Node {
            section: "0".into(),
            mime_type: "text/plain".into(),
            params: Vec::new(),
            disposition: None,
            encoding: "7bit".into(),
            octets: 10,
            children: Vec::new(),
        };
        let mut reading = Reading::new(&mut fake, FOLDER, UID, SMALL);
        reading.outline().await.unwrap();
        let fetched = reading.fetch(&node, 4096).await.unwrap();
        assert!(fetched.complete);
        assert_eq!(String::from_utf8(fetched.data).unwrap(), body);
    }
}
