//! A session's own record, read backwards from its end by byte offset: a
//! page of its newest exchanges, a search through them, or one call's whole
//! output. Each exchange is folded by session memory's [`fold`], redacted
//! before anything of it is cut. The person reads its [`messages`] instead,
//! each as it was said. Pure over a record's byte ranges.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::time::Instant;

use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};

use crate::ledger;
use crate::memory::harvest::CodexParts;
use crate::memory::record::{cleaned, clip, elide_middle, fold, Asker, Exchange, Part};
use crate::memory::Redactor;
use crate::model::Engine;

/// How much of a record is read at a time.
pub const CHUNK: u64 = 1 << 20;
/// The most characters of rendered exchanges one page holds.
pub const PAGE_CHARS: usize = 12_000;
/// The most of a record one search or step lookup reads.
pub const SCAN_BYTES: u64 = 32 << 20;
/// The most hits one search gives.
const HITS_MAX: usize = 20;
/// How much of an exchange is shown on each side of a hit.
const SNIPPET: usize = 150;
/// The most of one call's output a step lookup gives.
pub const STEP_MAX: usize = 12_000;

/// The most characters of one message's text, and of all a page's messages.
pub const MESSAGE_CHARS: usize = 16_000;
pub const MESSAGES_CHARS: usize = 64_000;
/// The most tools a message names, and the most of each name.
const TOOLS_MAX: usize = 20;
const TOOL_CHARS: usize = 64;

/// A record's bytes, read by range.
pub trait Ranges {
    fn size(&self) -> u64;
    fn read_at(&self, at: u64, len: u64) -> io::Result<Vec<u8>>;
}

impl Ranges for [u8] {
    fn size(&self) -> u64 {
        self.len() as u64
    }

    fn read_at(&self, at: u64, len: u64) -> io::Result<Vec<u8>> {
        let start = usize::try_from(at).unwrap_or(usize::MAX).min(self.len());
        let end = usize::try_from(at.saturating_add(len))
            .unwrap_or(usize::MAX)
            .min(self.len());
        Ok(self[start..end].to_vec())
    }
}

/// How far a scan may read: bytes, and until when.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    pub bytes: u64,
    pub until: Option<Instant>,
}

/// One exchange's span of a record, and its parts in order; `partial` when
/// only its tail was read before the budget ran out.
struct Span {
    start: u64,
    parts: Vec<Part>,
    partial: bool,
}

/// A record's exchanges, newest first, each from the line that opens it
/// (a prompt, or an engine's summary of what came before) to the next;
/// the budget running out inside one, its tail.
struct Spans<'a, R: ?Sized> {
    r: &'a R,
    engine: Engine,
    pos: u64,
    carry: Vec<u8>,
    lines: VecDeque<(u64, Vec<u8>)>,
    parts: VecDeque<Part>,
    /// The earliest line read of the exchange not yet opened.
    earliest: Option<Vec<u8>>,
    /// Where the last line read starts.
    last: Option<u64>,
    read: u64,
    budget: Budget,
    /// Ran out of budget before the record's start.
    cut: bool,
    tail_given: bool,
}

impl<'a, R: Ranges + ?Sized> Spans<'a, R> {
    fn new(r: &'a R, engine: Engine, end: u64, budget: Budget) -> Self {
        Self {
            r,
            engine,
            pos: end.min(r.size()),
            carry: Vec::new(),
            lines: VecDeque::new(),
            parts: VecDeque::new(),
            earliest: None,
            last: None,
            read: 0,
            budget,
            cut: false,
            tail_given: false,
        }
    }

    fn spent(&self) -> bool {
        self.read >= self.budget.bytes || self.budget.until.is_some_and(|u| Instant::now() >= u)
    }

    /// The record's whole lines, newest first, with their offsets.
    fn line(&mut self) -> io::Result<Option<(u64, Vec<u8>)>> {
        while self.lines.is_empty() {
            if self.pos == 0 {
                return Ok((!self.carry.is_empty()).then(|| (0, std::mem::take(&mut self.carry))));
            }
            if self.spent() {
                self.cut = true;
                return Ok(None);
            }
            let start = self.pos.saturating_sub(CHUNK);
            let mut buf = self.r.read_at(start, self.pos - start)?;
            self.read += self.pos - start;
            buf.append(&mut self.carry);
            let mut pieces = buf.split(|b| *b == b'\n');
            let first = pieces.next().unwrap_or_default().to_vec();
            let mut at = start + first.len() as u64 + 1;
            for piece in pieces {
                if !piece.is_empty() {
                    self.lines.push_back((at, piece.to_vec()));
                }
                at += piece.len() as u64 + 1;
            }
            match start {
                0 if !first.is_empty() => self.lines.push_front((0, first)),
                _ => self.carry = first,
            }
            self.pos = start;
        }
        Ok(self.lines.pop_back())
    }

    fn parts_of(&self, line: &[u8]) -> Vec<Part> {
        match self.engine {
            Engine::Claude => ledger::claude_read(line, false, true).parts,
            Engine::Codex => ledger::codex_read(line, None, Some(&mut CodexParts::default())).parts,
            Engine::Gemini
            | Engine::Copilot
            | Engine::OpenCode
            | Engine::Cursor
            | Engine::Devin
            | Engine::Custom => Vec::new(),
        }
    }

    fn next_span(&mut self) -> io::Result<Option<Span>> {
        while let Some((at, line)) = self.line()? {
            let parts = self.parts_of(&line);
            let opens = parts
                .iter()
                .any(|p| matches!(p, Part::Ask { .. } | Part::Compacted { .. }));
            parts
                .into_iter()
                .rev()
                .for_each(|p| self.parts.push_front(p));
            self.last = Some(at);
            if opens {
                self.earliest = None;
                return Ok(Some(Span {
                    start: at,
                    parts: std::mem::take(&mut self.parts).into(),
                    partial: false,
                }));
            }
            self.earliest = Some(line);
        }
        Ok(self.tail())
    }

    /// Once the budget runs out, what was read of the exchange it ran out
    /// inside, opened at its earliest line's time, from that line: the
    /// next read goes on from there, and from where reading stopped when
    /// not a line was read whole.
    fn tail(&mut self) -> Option<Span> {
        if !self.cut || std::mem::replace(&mut self.tail_given, true) {
            return None;
        }
        let opened = self
            .earliest
            .take()
            .and_then(|line| serde_json::from_slice::<Value>(&line).ok())
            .and_then(|v| crate::memory::harvest::time(&v, "/timestamp"))
            .map(|at| Part::Ask {
                key: String::new(),
                at,
                asker: Asker::Unknown,
                text: String::new(),
            });
        Some(Span {
            start: self.last.unwrap_or(self.pos),
            parts: opened
                .into_iter()
                .chain(std::mem::take(&mut self.parts))
                .collect(),
            partial: true,
        })
    }
}

/// An exchange folded from its parts, redacted.
fn folded(parts: Vec<Part>, redactor: &dyn Redactor) -> Option<Exchange> {
    let (open, closed) = fold(None, parts, redactor);
    closed.into_iter().next().or(open)
}

/// How much of an exchange a page shows.
#[derive(Debug, Clone, Copy)]
struct Shown {
    ask: usize,
    answer: usize,
    steps: usize,
    step: usize,
    files: usize,
    errors: usize,
}

/// From the most an exchange shows to the least, tried in turn until it
/// fits.
const SHOWN: [Shown; 3] = [
    Shown {
        ask: 2000,
        answer: 3000,
        steps: 30,
        step: usize::MAX,
        files: 20,
        errors: 10,
    },
    Shown {
        ask: 600,
        answer: 1000,
        steps: 10,
        step: 200,
        files: 5,
        errors: 3,
    },
    Shown {
        ask: 200,
        answer: 300,
        steps: 3,
        step: 80,
        files: 0,
        errors: 1,
    },
];

/// An exchange as a page shows it, `partial` when only its tail was read.
fn render(x: &Exchange, partial: bool, s: Shown) -> Value {
    let earlier = x.steps.len().saturating_sub(s.steps);
    let steps: Vec<Value> = x.steps[earlier..]
        .iter()
        .map(|st| {
            json!({
                "id": st.id,
                "tool": st.tool,
                "input": elide_middle(&st.input, s.step),
                "result": elide_middle(&st.result, s.step),
                "failed": st.failed,
            })
        })
        .collect();
    let mut v = json!({
        "at": x.at,
        "ended": x.ended,
        "asker": x.asker,
        "ask": elide_middle(&x.ask, s.ask),
        "answer": elide_middle(&x.answer, s.answer),
        "steps": steps,
        "files": x.files.iter().take(s.files).collect::<Vec<_>>(),
        "errors": x.errors.iter().take(s.errors).collect::<Vec<_>>(),
        "compaction": x.compaction,
        "redacted": x.redacted,
        "flagged": x.flagged,
    });
    if earlier > 0 {
        v["earlier_steps"] = json!(earlier);
    }
    if partial {
        v["partial"] = json!(true);
    }
    v
}

fn chars_of(v: &Value) -> usize {
    v.to_string().chars().count()
}

/// A page of a record's newest exchanges.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Page {
    pub exchanges: Vec<Value>,
    /// Where the page before this one ends; none at the record's start.
    pub before: Option<u64>,
}

/// The exchanges that end at `end`, newest first, as many as fit
/// [`PAGE_CHARS`] within `budget`; at least one, cut to fit, and only its
/// tail, said partial, when the budget runs out inside it.
pub fn page<R: Ranges + ?Sized>(
    r: &R,
    engine: Engine,
    end: u64,
    redactor: &dyn Redactor,
    budget: Budget,
) -> io::Result<Page> {
    let mut spans = Spans::new(r, engine, end, budget);
    let mut exchanges = Vec::new();
    let mut used = 0;
    let mut before = None;
    while let Some(span) = spans.next_span()? {
        let Some(x) = folded(span.parts, redactor) else {
            before = Some(span.start);
            continue;
        };
        let first = exchanges.is_empty();
        let shown = match first {
            true => SHOWN
                .iter()
                .map(|s| render(&x, span.partial, *s))
                .find(|v| chars_of(v) <= PAGE_CHARS)
                .unwrap_or_else(|| render(&x, span.partial, SHOWN[SHOWN.len() - 1])),
            false => render(&x, span.partial, SHOWN[0]),
        };
        let size = chars_of(&shown);
        if !first && used + size > PAGE_CHARS {
            break;
        }
        used += size;
        exchanges.push(shown);
        before = Some(span.start);
    }
    Ok(Page {
        exchanges,
        before: before.filter(|b| *b > 0),
    })
}

/// Who said a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Person,
    Desk,
    /// Another session, on Desk's line.
    Session,
    Engine,
}

impl Role {
    /// Whose words a prompt from `asker` is; no one's when its engine
    /// prompted itself.
    fn of(asker: Asker) -> Option<Self> {
        match asker {
            Asker::Person => Some(Self::Person),
            Asker::Desk => Some(Self::Desk),
            Asker::Session => Some(Self::Session),
            Asker::Unknown => None,
        }
    }
}

/// One message of a conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Message {
    /// The record and where in it the message starts: the same however often
    /// it is read, and a cursor for the page before it.
    pub id: String,
    pub role: Role,
    /// Empty when the engine went to work without a word.
    pub text: String,
    pub at: DateTime<Utc>,
    /// The names of the tools the engine used after it, each once, in order.
    /// The newest message's may still grow.
    pub tools: Vec<String>,
    /// How many secrets were hidden in it.
    pub hidden: u32,
}

/// A page of a conversation, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Messages {
    pub messages: Vec<Message>,
    /// The cursor of the page before this one; none at the record's start. A
    /// page may have it and no message, when what was read of the record
    /// held none.
    pub before: Option<String>,
}

/// A message as its record has it, and where it starts.
struct Saying {
    start: u64,
    role: Role,
    text: String,
    at: DateTime<Utc>,
    tools: Vec<String>,
}

/// A record's messages, newest first.
struct Sayings<'a, R: ?Sized> {
    lines: Spans<'a, R>,
    /// The tools used since the message still to be found, newest first,
    /// and the earliest line that used one.
    tools: Vec<String>,
    used_from: Option<(u64, Vec<u8>)>,
    found: VecDeque<Saying>,
    /// Where the last line read starts.
    reached: Option<u64>,
}

fn said_at(line: &[u8]) -> Option<DateTime<Utc>> {
    serde_json::from_slice::<Value>(line)
        .ok()
        .and_then(|v| crate::memory::harvest::time(&v, "/timestamp"))
}

impl<R: Ranges + ?Sized> Sayings<'_, R> {
    fn next_saying(&mut self) -> io::Result<Option<Saying>> {
        while self.found.is_empty() {
            let Some((start, line)) = self.lines.line()? else {
                return Ok(match self.lines.cut {
                    true => None,
                    false => self.wordless(),
                });
            };
            self.reached = Some(start);
            self.take(start, line);
        }
        Ok(self.found.pop_front())
    }

    fn take(&mut self, start: u64, line: Vec<u8>) {
        let mut words: Vec<String> = Vec::new();
        let mut tools: Vec<String> = Vec::new();
        for part in self.lines.parts_of(&line) {
            match part {
                Part::Ask {
                    at, asker, text, ..
                } => {
                    let wordless = self.wordless();
                    self.found.extend(wordless);
                    self.found.extend(Role::of(asker).map(|role| Saying {
                        start,
                        role,
                        text: match role {
                            Role::Desk | Role::Session => crate::line::unmarked(&text).to_string(),
                            Role::Person | Role::Engine => text,
                        },
                        at,
                        tools: Vec::new(),
                    }));
                }
                Part::Compacted { .. } => {
                    let wordless = self.wordless();
                    self.found.extend(wordless);
                }
                Part::Text(text) if !text.trim().is_empty() => words.push(text),
                Part::Call { tool, .. } => tools.push(tool),
                Part::Text(_) | Part::Result { .. } | Part::End { .. } => {}
            }
        }
        let used = !tools.is_empty();
        self.tools.extend(tools.into_iter().rev());
        if !words.is_empty() {
            self.used_from = None;
            let tools = self.tools_used();
            self.found.extend(said_at(&line).map(|at| Saying {
                start,
                role: Role::Engine,
                text: words.join("\n\n"),
                at,
                tools,
            }));
        } else if used {
            self.used_from = Some((start, line));
        }
    }

    /// The work the engine did before it said anything, as a message.
    fn wordless(&mut self) -> Option<Saying> {
        let (start, line) = self.used_from.take()?;
        let tools = self.tools_used();
        said_at(&line).map(|at| Saying {
            start,
            role: Role::Engine,
            text: String::new(),
            at,
            tools,
        })
    }

    fn tools_used(&mut self) -> Vec<String> {
        let mut seen = HashSet::new();
        std::mem::take(&mut self.tools)
            .into_iter()
            .rev()
            .filter(|tool| seen.insert(tool.clone()))
            .take(TOOLS_MAX)
            .map(|tool| clip(&tool, TOOL_CHARS))
            .collect()
    }
}

/// The messages of the record `file` that end at `end`: the newest `limit`
/// that fit [`MESSAGES_CHARS`] within `budget`, oldest first. A message the
/// budget runs out inside is left whole to the page before, unless it alone
/// outlasts a budget: then the tools read so far go unnamed.
pub fn messages<R: Ranges + ?Sized>(
    r: &R,
    engine: Engine,
    file: &str,
    end: u64,
    limit: usize,
    redactor: &dyn Redactor,
    budget: Budget,
) -> io::Result<Messages> {
    let mut sayings = Sayings {
        lines: Spans::new(r, engine, end, budget),
        tools: Vec::new(),
        used_from: None,
        found: VecDeque::new(),
        reached: None,
    };
    let mut messages = VecDeque::new();
    let mut before = None;
    let mut chars = 0;
    while messages.len() < limit {
        let Some(saying) = sayings.next_saying()? else {
            before = match (sayings.lines.cut, messages.is_empty()) {
                (false, _) => None,
                (true, true) => Some(sayings.reached.unwrap_or(sayings.lines.pos)),
                (true, false) => before,
            };
            break;
        };
        let mut hidden = 0;
        let text = cleaned(redactor, &saying.text, &mut hidden, None);
        let text = elide_middle(text.trim(), MESSAGE_CHARS);
        chars += std::iter::once(&text)
            .chain(&saying.tools)
            .map(|t| t.chars().count())
            .sum::<usize>();
        if !messages.is_empty() && chars > MESSAGES_CHARS {
            break;
        }
        before = Some(saying.start);
        messages.push_front(Message {
            id: cursor(file, saying.start),
            role: saying.role,
            text,
            at: saying.at,
            tools: saying.tools,
            hidden,
        });
    }
    Ok(Messages {
        messages: messages.into(),
        before: before.filter(|b| *b > 0).map(|b| cursor(file, b)),
    })
}

/// Where a search found its words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hit {
    pub exchange_at: DateTime<Utc>,
    #[serde(rename = "where")]
    pub place: String,
    pub snippet: String,
}

/// What a search found, newest first, and where to search on from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Found {
    pub hits: Vec<Hit>,
    pub before: Option<u64>,
}

/// `text`'s characters lowercased, each with the index of the character
/// it was lowered from.
fn lowered(text: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    text.chars()
        .enumerate()
        .flat_map(|(i, c)| c.to_lowercase().map(move |l| (i, l)))
}

/// `text` around the first place it holds `query`, in any case; none for
/// an empty `query`.
fn snippet(text: &str, query: &str) -> Option<String> {
    let needle: Vec<char> = lowered(query).map(|(_, c)| c).collect();
    let hay: Vec<(usize, char)> = lowered(text).collect();
    let at = (!needle.is_empty())
        .then(|| {
            hay.windows(needle.len())
                .position(|w| w.iter().map(|(_, c)| c).eq(&needle))
        })
        .flatten()?;
    let from = hay[at].0.saturating_sub(SNIPPET);
    let to = hay[at + needle.len() - 1].0 + 1 + SNIPPET;
    Some(text.chars().skip(from).take(to - from).collect())
}

/// Each place in `x` that holds `query`, as hits.
fn hits_in(x: &Exchange, query: &str) -> Vec<Hit> {
    let steps = x.steps.iter().flat_map(|s| {
        [&s.input, &s.result]
            .into_iter()
            .map(move |t| (format!("step {}", s.tool), t.as_str()))
    });
    [
        ("ask".to_string(), x.ask.as_str()),
        ("answer".into(), x.answer.as_str()),
    ]
    .into_iter()
    .chain(steps)
    .chain(x.errors.iter().map(|e| ("error".to_string(), e.as_str())))
    .filter_map(|(place, text)| {
        snippet(text, query).map(|snippet| Hit {
            exchange_at: x.at,
            place,
            snippet,
        })
    })
    .collect()
}

/// The places in the exchanges that end at `end` holding `query` in any
/// case, newest first: searched in their redacted text, so a secret is
/// never found by its own words. Stops at [`HITS_MAX`] or `budget`, saying
/// where to go on from; an exchange's hits are never split, all of the
/// first's given however many.
pub fn search<R: Ranges + ?Sized>(
    r: &R,
    engine: Engine,
    end: u64,
    redactor: &dyn Redactor,
    query: &str,
    budget: Budget,
) -> io::Result<Found> {
    let query = query.trim();
    let mut spans = Spans::new(r, engine, end, budget);
    let mut hits = Vec::new();
    let mut before = None;
    let mut full = false;
    while let Some(span) = spans.next_span()? {
        let found = folded(span.parts, redactor)
            .map(|x| hits_in(&x, query))
            .unwrap_or_default();
        let over = !hits.is_empty() && hits.len() + found.len() > HITS_MAX;
        if !over {
            hits.extend(found);
            before = Some(span.start);
        }
        full = over || hits.len() >= HITS_MAX;
        if full {
            break;
        }
    }
    let more = full || spans.cut;
    Ok(Found {
        hits,
        before: before.filter(|b| *b > 0 && more),
    })
}

/// One call, its output whole as far as [`STEP_MAX`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Call {
    pub id: String,
    pub tool: String,
    pub input: String,
    pub result: Option<String>,
    pub failed: bool,
}

/// The call `id` among the exchanges that end at `end`, redacted: none when
/// it isn't within `budget`.
pub fn step<R: Ranges + ?Sized>(
    r: &R,
    engine: Engine,
    end: u64,
    redactor: &dyn Redactor,
    id: &str,
    budget: Budget,
) -> io::Result<Option<Call>> {
    let clean = |text: &str| elide_middle(&redactor.stored(text).text, STEP_MAX);
    let mut spans = Spans::new(r, engine, end, budget);
    while let Some(span) = spans.next_span()? {
        let result = span.parts.iter().find_map(|p| match p {
            Part::Result {
                id: of,
                text,
                failed,
            } if of == id => Some((clean(text), *failed)),
            _ => None,
        });
        let call = span.parts.iter().find_map(|p| match p {
            Part::Call {
                id: of,
                tool,
                input,
                ..
            } if of == id => Some((tool.clone(), clean(input))),
            _ => None,
        });
        if let Some((tool, input)) = call {
            return Ok(Some(Call {
                id: id.to_string(),
                tool,
                input,
                failed: result.as_ref().is_some_and(|(_, f)| *f),
                result: result.map(|(t, _)| t),
            }));
        }
    }
    Ok(None)
}

/// A page's cursor: the record it was read from and the offset before it.
pub fn cursor(file: &str, offset: u64) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{file}:{offset}"))
}

/// The record and offset a cursor names, when it is one.
pub fn read_cursor(cursor: &str) -> Option<(String, u64)> {
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor.trim())
        .ok()?;
    let text = String::from_utf8(raw).ok()?;
    let (file, offset) = text.rsplit_once(':')?;
    Some((file.to_string(), offset.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::record::ELIDED;
    use crate::memory::Redacted;
    use std::borrow::Cow;

    const ALL: Budget = Budget {
        bytes: u64::MAX,
        until: None,
    };

    struct Hides;
    impl Redactor for Hides {
        fn stored<'a>(&self, text: &'a str) -> Redacted<'a> {
            match text.contains("SECRET-") {
                true => Redacted {
                    text: Cow::Owned(text.replace("SECRET-abc", "[secret]")),
                    count: 1,
                },
                false => Redacted {
                    text: Cow::Borrowed(text),
                    count: 0,
                },
            }
        }
    }

    fn ts(n: u32) -> String {
        format!("2026-11-21T23:{:02}:00Z", n % 60)
    }

    fn ask(n: u32, text: &str) -> String {
        json!({"type": "user", "uuid": format!("u{n}"), "timestamp": ts(n),
            "message": {"role": "user", "content": text}})
        .to_string()
    }

    fn reply(n: u32, text: &str) -> String {
        json!({"type": "assistant", "timestamp": ts(n),
            "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": text}]}})
        .to_string()
    }

    fn call(n: u32, id: &str, command: &str) -> String {
        json!({"type": "assistant", "timestamp": ts(n),
            "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use", "id": id,
                "name": "Bash", "input": {"command": command}}]}})
        .to_string()
    }

    fn result(n: u32, id: &str, text: &str) -> String {
        json!({"type": "user", "timestamp": ts(n),
            "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": text}]}})
        .to_string()
    }

    fn codex_said(n: u32, role: &str, kind: &str, text: &str) -> String {
        json!({"timestamp": ts(n), "type": "response_item", "payload": {"type": "message",
            "role": role, "content": [{"type": kind, "text": text}]}})
        .to_string()
    }

    fn record(lines: &[String]) -> Vec<u8> {
        lines
            .iter()
            .flat_map(|l| format!("{l}\n").into_bytes())
            .collect()
    }

    fn exchanges(n: u32) -> Vec<String> {
        (0..n)
            .flat_map(|i| {
                [
                    ask(i, &format!("question {i}")),
                    reply(i, &format!("answer {i}")),
                ]
            })
            .collect()
    }

    fn asks(p: &Page) -> Vec<String> {
        p.exchanges
            .iter()
            .map(|x| x["ask"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_page_holds_the_newest_exchanges_first_and_says_where_the_next_ends() {
        let r = record(&exchanges(3));
        let p = page(r.as_slice(), Engine::Claude, r.len() as u64, &Hides, ALL).unwrap();
        assert_eq!(asks(&p), ["question 2", "question 1", "question 0"]);
        assert_eq!(p.before, None, "the whole record fits");
        let big: Vec<String> = (0..40)
            .flat_map(|i| [ask(i, &"q".repeat(1500)), reply(i, &"a".repeat(2500))])
            .collect();
        let r = record(&big);
        let p = page(r.as_slice(), Engine::Claude, r.len() as u64, &Hides, ALL).unwrap();
        assert!(p.exchanges.len() > 1 && p.exchanges.len() < 40);
        assert!(p.exchanges.iter().map(chars_of).sum::<usize>() <= PAGE_CHARS);
        let next = page(r.as_slice(), Engine::Claude, p.before.unwrap(), &Hides, ALL).unwrap();
        assert_eq!(
            next.exchanges[0]["at"],
            json!(ts(40 - 1 - p.exchanges.len() as u32))
        );
    }

    #[test]
    fn a_page_always_holds_one_exchange_cut_to_fit() {
        let huge = vec![ask(0, &"q".repeat(50_000)), reply(0, &"a".repeat(80_000))];
        let r = record(&huge);
        let p = page(r.as_slice(), Engine::Claude, r.len() as u64, &Hides, ALL).unwrap();
        assert_eq!(p.exchanges.len(), 1);
        assert!(chars_of(&p.exchanges[0]) <= PAGE_CHARS);
        assert!(p.exchanges[0]["answer"].as_str().unwrap().contains(ELIDED));
    }

    #[test]
    fn a_line_across_a_chunk_boundary_is_read_whole_and_a_partial_last_line_is_left_out() {
        let filler = "x".repeat(usize::try_from(CHUNK).unwrap());
        let mut r = record(&[ask(0, "first"), reply(0, &filler), ask(1, "second")]);
        r.extend_from_slice(b"{\"type\":\"assistant\",\"timest");
        let p = page(r.as_slice(), Engine::Claude, r.len() as u64, &Hides, ALL).unwrap();
        assert_eq!(asks(&p)[0], "second");
        let found = search(
            r.as_slice(),
            Engine::Claude,
            r.len() as u64,
            &Hides,
            "FIRST",
            ALL,
        )
        .unwrap();
        assert_eq!(found.hits.len(), 1, "found across the boundary");
        assert_eq!(found.hits[0].place, "ask");
    }

    #[test]
    fn a_search_never_matches_a_secret_and_stops_at_its_budget_with_a_cursor() {
        let r = record(&[
            ask(0, "deploy with SECRET-abc"),
            reply(0, "deployed"),
            ask(1, "and again"),
            reply(1, "deployed again"),
        ]);
        let all =
            |q: &str| search(r.as_slice(), Engine::Claude, r.len() as u64, &Hides, q, ALL).unwrap();
        assert!(all("SECRET-abc").hits.is_empty());
        assert_eq!(all("[secret]").hits.len(), 1);
        assert_eq!(all("deployed").hits.len(), 2);
        let filler: Vec<String> = (0..3)
            .flat_map(|i| {
                [
                    ask(i, "old"),
                    reply(i, &"z".repeat(usize::try_from(CHUNK).unwrap())),
                ]
            })
            .chain([ask(9, "new"), reply(9, "new")])
            .collect();
        let r = record(&filler);
        let budget = Budget {
            bytes: CHUNK,
            until: None,
        };
        let found = search(
            r.as_slice(),
            Engine::Claude,
            r.len() as u64,
            &Hides,
            "old",
            budget,
        )
        .unwrap();
        assert!(found.before.is_some(), "it says where to search on from");
    }

    #[test]
    fn a_step_gives_its_whole_output_head_and_tail() {
        let out = format!("HEAD{}TAIL SECRET-abc", "m".repeat(30_000));
        let r = record(&[
            ask(0, "run"),
            call(0, "toolu_1", "cargo test"),
            result(1, "toolu_1", &out),
            reply(2, "done"),
        ]);
        let found = step(
            r.as_slice(),
            Engine::Claude,
            r.len() as u64,
            &Hides,
            "toolu_1",
            ALL,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            (found.tool.as_str(), found.input.as_str()),
            ("Bash", "cargo test")
        );
        let text = found.result.unwrap();
        assert!(text.starts_with("HEAD") && text.ends_with("TAIL [secret]"));
        assert!(text.contains(ELIDED));
        assert!(text.chars().count() <= STEP_MAX);
        assert_eq!(
            step(
                r.as_slice(),
                Engine::Claude,
                r.len() as u64,
                &Hides,
                "nope",
                ALL
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn a_cursor_round_trips_and_junk_is_none() {
        let c = cursor("16777220-4242", 1234);
        assert_eq!(read_cursor(&c), Some(("16777220-4242".into(), 1234)));
        assert_eq!(read_cursor("not a cursor!"), None);
        let unread = |text: &str| {
            read_cursor(&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text))
        };
        assert_eq!(unread("no offset"), None);
        assert_eq!(unread("x:minus"), None);
    }

    #[test]
    fn an_exchange_past_the_budget_is_paged_from_its_tail_to_its_head() {
        let out = "o".repeat(200_000);
        let lines: Vec<String> = [ask(0, "first"), reply(0, "done"), ask(1, "big")]
            .into_iter()
            .chain((0..20).flat_map(|i| {
                let id = format!("toolu_{i}");
                [call(2 + i, &id, "make"), result(2 + i, &id, &out)]
            }))
            .chain([reply(30, "finished")])
            .collect();
        let r = record(&lines);
        let budget = Budget {
            bytes: CHUNK,
            until: None,
        };
        let p = page(r.as_slice(), Engine::Claude, r.len() as u64, &Hides, budget).unwrap();
        assert_eq!(p.exchanges.len(), 1);
        let tail = &p.exchanges[0];
        assert_eq!(tail["partial"], json!(true));
        assert_eq!(tail["answer"], json!("finished"));
        assert_eq!(tail["ask"], json!(""));
        assert!(tail["at"].as_str().unwrap() > ts(2).as_str());
        let mut end = p.before.expect("it says where to page on from");
        let mut asked = Vec::new();
        for _ in 0..10 {
            let p = page(r.as_slice(), Engine::Claude, end, &Hides, budget).unwrap();
            asked.extend(asks(&p).into_iter().filter(|a| !a.is_empty()));
            let Some(before) = p.before else { break };
            assert!(before < end, "each page goes on");
            end = before;
        }
        assert_eq!(asked, ["big", "first"]);
    }

    #[test]
    fn a_newest_line_past_the_budget_is_stepped_over() {
        let r = record(&[
            ask(0, "first"),
            reply(0, "done"),
            reply(1, &"x".repeat(3 * usize::try_from(CHUNK).unwrap())),
        ]);
        let budget = Budget {
            bytes: CHUNK,
            until: None,
        };
        let mut end = r.len() as u64;
        let mut asked = Vec::new();
        for _ in 0..10 {
            let p = page(r.as_slice(), Engine::Claude, end, &Hides, budget).unwrap();
            asked.extend(asks(&p));
            let Some(before) = p.before else { break };
            assert!(before < end);
            end = before;
        }
        assert_eq!(asked, ["first"]);
    }

    /// An exchange holding `query` in its ask and `steps` calls' input and
    /// output.
    fn hits(n: u32, steps: u32) -> Vec<String> {
        std::iter::once(ask(n * 100, "hit"))
            .chain((0..steps).flat_map(|i| {
                let id = format!("toolu_{n}_{i}");
                [
                    call(n * 100 + i, &id, "hit"),
                    result(n * 100 + i, &id, "hit"),
                ]
            }))
            .chain([reply(n * 100 + 99, "done")])
            .collect()
    }

    #[test]
    fn a_search_never_splits_an_exchanges_hits_across_pages() {
        let search_from =
            |r: &[u8], end: u64| search(r, Engine::Claude, end, &Hides, "HIT", ALL).unwrap();
        let r = record(&[hits(0, 5), hits(1, 7)].concat());
        let first = search_from(&r, r.len() as u64);
        assert_eq!(first.hits.len(), 15);
        let rest = search_from(&r, first.before.expect("more to search"));
        assert_eq!(rest.hits.len(), 11);
        assert_eq!(rest.before, None);
        let r = record(&[hits(0, 0), hits(1, 12)].concat());
        let first = search_from(&r, r.len() as u64);
        assert_eq!(first.hits.len(), 25, "the first exchange's hits whole");
        let rest = search_from(&r, first.before.expect("more to search"));
        assert_eq!(rest.hits.len(), 1);
    }

    #[test]
    fn a_snippet_is_cut_around_its_hit_in_characters_whatever_their_case() {
        let text = format!("{}NEEDLE{}", "İ".repeat(200), "z".repeat(200));
        let got = snippet(&text, "needle").unwrap();
        assert!(got.contains("NEEDLE"));
        assert_eq!(got.chars().count(), SNIPPET * 2 + "needle".len());
        assert_eq!(snippet("anything", ""), None);
        assert_eq!(snippet("anything", "nope"), None);
    }

    #[test]
    fn a_codex_rollout_pages_through_its_own_reader() {
        let r = record(&[
            codex_said(0, "user", "input_text", "fix the build"),
            codex_said(1, "assistant", "output_text", "fixed"),
            codex_said(2, "user", "input_text", "now test it"),
        ]);
        let p = page(r.as_slice(), Engine::Codex, r.len() as u64, &Hides, ALL).unwrap();
        assert_eq!(asks(&p), ["now test it", "fix the build"]);
    }

    fn told(r: &[u8], engine: Engine, end: u64, limit: usize, budget: Budget) -> Messages {
        messages(r, engine, "f", end, limit, &Hides, budget).unwrap()
    }

    fn all_told(r: &[u8], engine: Engine) -> Vec<Message> {
        let all = told(r, engine, r.len() as u64, usize::MAX, ALL);
        assert_eq!(all.before, None);
        all.messages
    }

    fn end_of(before: &str) -> u64 {
        read_cursor(before).unwrap().1
    }

    /// Every message of `r`, read `limit` at a time from its newest.
    fn walked(r: &[u8], limit: usize, budget: Budget) -> Vec<Message> {
        let mut end = r.len() as u64;
        let mut all = Vec::new();
        loop {
            let page = told(r, Engine::Claude, end, limit, budget);
            assert!(page.messages.len() <= limit);
            all.splice(0..0, page.messages);
            let Some(before) = page.before else {
                return all;
            };
            assert!(end_of(&before) < end, "each page goes on");
            end = end_of(&before);
        }
    }

    fn worked() -> Vec<String> {
        vec![
            ask(0, "Fix the login"),
            call(1, "t1", "cat .env"),
            result(1, "t1", "KEY=private"),
            reply(2, "Found it."),
            call(3, "t2", "cargo test"),
            result(3, "t2", "ok"),
            call(4, "t3", "cargo fmt"),
            reply(5, "Fixed."),
            ask(6, "<task-notification>a build ended</task-notification>"),
            call(7, "t4", "git log"),
            ask(
                8,
                "[Desk m:7f3a09bc] acme-web (a Codex session, hop 1) tells you: merged",
            ),
            ask(
                9,
                "[Desk m:0a1b2c3d] Ada, the person's overseer on Desk asks you: done?",
            ),
            reply(10, "Yes."),
        ]
    }

    #[test]
    fn a_conversation_is_what_each_said_with_the_names_of_the_tools_used_after_it() {
        let r = record(&worked());
        let all = all_told(&r, Engine::Claude);
        let said: Vec<(Role, &str, Vec<&str>)> = all
            .iter()
            .map(|m| {
                let tools = m.tools.iter().map(String::as_str).collect();
                (m.role, m.text.as_str(), tools)
            })
            .collect();
        assert_eq!(
            said,
            [
                (Role::Person, "Fix the login", vec![]),
                (Role::Engine, "", vec!["Bash"]),
                (Role::Engine, "Found it.", vec!["Bash"]),
                (Role::Engine, "Fixed.", vec![]),
                (Role::Engine, "", vec!["Bash"]),
                (
                    Role::Session,
                    "acme-web (a Codex session, hop 1) tells you: merged",
                    vec![]
                ),
                (
                    Role::Desk,
                    "Ada, the person's overseer on Desk asks you: done?",
                    vec![]
                ),
                (Role::Engine, "Yes.", vec![]),
            ]
        );
        assert_eq!(json!(all[1].at), json!(ts(1)));
        let sent = serde_json::to_string(&all).unwrap();
        for inside in ["private", ".env", "cargo", "build ended"] {
            assert!(!sent.contains(inside), "{inside}");
        }
    }

    #[test]
    fn a_conversation_reads_the_same_however_it_is_paged_and_however_much_follows() {
        let mut lines = worked();
        lines.extend(exchanges(30));
        let r = record(&lines);
        let whole = all_told(&r, Engine::Claude);
        let ids: HashSet<&str> = whole.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids.len(), whole.len());
        for limit in 1..=whole.len() {
            assert_eq!(walked(&r, limit, ALL), whole, "{limit} at a time");
        }
        let grown = record(&[lines, exchanges(3)].concat());
        assert_eq!(all_told(&grown, Engine::Claude)[..whole.len()], whole);
    }

    #[test]
    fn a_codex_conversation_tells_its_messages_apart() {
        let r = record(&[
            codex_said(0, "user", "input_text", "fix the build"),
            json!({"timestamp": ts(1), "type": "response_item", "payload": {
                "type": "function_call", "name": "shell", "call_id": "c1",
                "arguments": "{\"command\":[\"cat\",\"notes\"]}"}})
            .to_string(),
            codex_said(2, "assistant", "output_text", "fixed"),
            codex_said(3, "user", "input_text", "now test it"),
        ]);
        let all = all_told(&r, Engine::Codex);
        assert_eq!(
            all.iter()
                .map(|m| (m.role, m.text.as_str(), m.tools.len()))
                .collect::<Vec<_>>(),
            [
                (Role::Person, "fix the build", 0),
                (Role::Engine, "", 1),
                (Role::Engine, "fixed", 0),
                (Role::Person, "now test it", 0),
            ]
        );
        assert_eq!(all.iter().map(|m| &m.id).collect::<HashSet<_>>().len(), 4);
    }

    #[test]
    fn a_long_message_is_cut_only_once_its_secrets_are_hidden_and_says_how_many() {
        let half = "x".repeat(MESSAGE_CHARS / 2 - ELIDED.chars().count() / 2 - 5);
        let long = format!("{half}SECRET-abc{}", "y".repeat(MESSAGE_CHARS));
        let r = record(&[ask(0, &long), reply(1, "ok")]);
        let all = all_told(&r, Engine::Claude);
        assert_eq!(all[0].text.chars().count(), MESSAGE_CHARS);
        assert!(all[0].text.contains(ELIDED) && !all[0].text.contains("SECRET"));
        assert_eq!((all[0].hidden, all[1].hidden), (1, 0));
    }

    #[test]
    fn a_page_of_long_messages_holds_what_fits_and_the_next_goes_on() {
        let lines: Vec<String> = (0..12)
            .map(|i| reply(i, &"w".repeat(MESSAGE_CHARS)))
            .collect();
        let r = record(&lines);
        let page = told(&r, Engine::Claude, r.len() as u64, 100, ALL);
        assert_eq!(page.messages.len(), MESSAGES_CHARS / MESSAGE_CHARS);
        assert_eq!(walked(&r, 100, ALL).len(), lines.len());
    }

    #[test]
    fn a_read_that_runs_out_goes_on_and_loses_or_repeats_no_message() {
        let out = "o".repeat(400_000);
        let lines: Vec<String> = [ask(0, "first"), reply(1, "on it")]
            .into_iter()
            .chain((0..9).flat_map(|i| {
                let id = format!("t{i}");
                [call(2 + i, &id, "make"), result(2 + i, &id, &out)]
            }))
            .chain([reply(20, "finished"), ask(21, "thanks")])
            .collect();
        let r = record(&lines);
        let budget = Budget {
            bytes: CHUNK,
            until: None,
        };
        let newest = told(&r, Engine::Claude, r.len() as u64, 50, budget);
        assert_eq!(newest.messages.len(), 2);
        let before = end_of(newest.before.as_deref().unwrap());
        let between = told(&r, Engine::Claude, before, 50, budget);
        assert!(between.messages.is_empty() && between.before.is_some());
        let ids = |all: Vec<Message>| all.into_iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(
            ids(walked(&r, 50, budget)),
            ids(all_told(&r, Engine::Claude))
        );
    }
}
