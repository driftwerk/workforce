//! A command's text as the simple commands a shell runs.

/// The files a write may always land on, beside `/dev/fd/*`.
pub(super) const SINKS: &[&str] = &["/dev/null", "/dev/stdout", "/dev/stderr", "/dev/tty"];

/// A command's text read word by word.
#[derive(Debug, Default)]
pub(super) struct Script {
    pub commands: Vec<Simple>,
}

/// One simple command: its words, where it writes and reads, and what it
/// is given to read.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Simple {
    /// Its words, a substitution in one standing as `$()`.
    pub words: Vec<String>,
    pub writes: Vec<String>,
    pub reads: Vec<String>,
    /// A here-document's or here-string's body.
    pub stdin: Option<String>,
    /// It reads what the command before it writes (`a | b`).
    pub piped: bool,
    /// What its substitutions run (`$(…)`, backticks, `<(…)`, `>(…)`).
    pub inner: Vec<String>,
}

impl Simple {
    fn is_empty(&self) -> bool {
        self.words.is_empty()
            && self.writes.is_empty()
            && self.reads.is_empty()
            && self.stdin.is_none()
            && self.inner.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Redirect {
    Writes,
    Reads,
    HereString,
}

/// A here-document still to be read: the command it feeds, where its body
/// ends, and whether that line's leading tabs are dropped (`<<-`).
struct HereDocument {
    command: usize,
    delimiter: String,
    tabs: bool,
}

/// What a substitution stands as in a word.
const SUBSTITUTION: &str = "$()";

/// `text` as simple commands: `None` when it can't be read word by word (an
/// unclosed quote or substitution, a here-document with no delimiter).
pub(super) fn script(text: &str) -> Option<Script> {
    let chars = text.chars().collect::<Vec<_>>();
    Reader::new(&chars, 0, false)
        .read()
        .map(|(script, _)| script)
}

struct Reader<'a> {
    chars: &'a [char],
    at: usize,
    /// It reads a substitution, which its unmatched `)` ends.
    nested: bool,
    /// How many `(` it has read and not yet closed.
    depth: usize,
    script: Script,
    current: Simple,
    word: String,
    in_word: bool,
    pending: Option<Redirect>,
    documents: Vec<HereDocument>,
}

impl<'a> Reader<'a> {
    fn new(chars: &'a [char], at: usize, nested: bool) -> Self {
        Self {
            chars,
            at,
            nested,
            depth: 0,
            script: Script::default(),
            current: Simple::default(),
            word: String::new(),
            in_word: false,
            pending: None,
            documents: Vec::new(),
        }
    }

    fn next(&mut self) -> Option<char> {
        let c = self.chars.get(self.at).copied();
        self.at += usize::from(c.is_some());
        c
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn next_if(&mut self, c: char) -> bool {
        let is = self.peek() == Some(c);
        self.at += usize::from(is);
        is
    }

    /// The script read, and where its reading stopped: past a nested
    /// reader's closing `)`, or at the end of the text.
    fn read(mut self) -> Option<(Script, usize)> {
        while let Some(c) = self.next() {
            match c {
                '\'' => {
                    self.in_word = true;
                    loop {
                        match self.next()? {
                            '\'' => break,
                            c => self.word.push(c),
                        }
                    }
                }
                '"' => {
                    self.in_word = true;
                    loop {
                        match self.next()? {
                            '"' => break,
                            '`' => self.backticks()?,
                            '$' if self.next_if('(') => self.substitution()?,
                            '\\' => {
                                let c = self.next()?;
                                self.word.push(c);
                            }
                            c => self.word.push(c),
                        }
                    }
                }
                '\\' => match self.next() {
                    Some('\n') | None => {}
                    Some(c) => {
                        self.in_word = true;
                        self.word.push(c);
                    }
                },
                '`' => {
                    self.in_word = true;
                    self.backticks()?;
                }
                '$' if self.next_if('(') => {
                    self.in_word = true;
                    self.substitution()?;
                }
                '<' | '>' if self.peek() == Some('(') => {
                    self.next();
                    self.in_word = true;
                    self.substitution()?;
                }
                '#' if !self.in_word => {
                    while self.peek().is_some_and(|c| c != '\n') {
                        self.next();
                    }
                }
                '<' => {
                    self.drop_descriptor();
                    self.end_word();
                    if self.next_if('<') {
                        if self.next_if('<') {
                            self.pending = Some(Redirect::HereString);
                        } else {
                            let tabs = self.next_if('-');
                            self.here_document(tabs)?;
                        }
                    } else if self.next_if('>') {
                        self.pending = Some(Redirect::Writes);
                    } else {
                        self.next_if('&');
                        self.pending = Some(Redirect::Reads);
                    }
                }
                '>' => {
                    self.drop_descriptor();
                    self.end_word();
                    self.next_if('>');
                    let _ = self.next_if('|') || self.next_if('&');
                    self.pending = Some(Redirect::Writes);
                }
                '&' if self.peek() == Some('>') => {
                    self.end_word();
                    self.next();
                    self.next_if('>');
                    self.pending = Some(Redirect::Writes);
                }
                '|' => {
                    let piped = !self.next_if('|');
                    self.next_if('&');
                    self.end_command(piped);
                }
                '\n' => {
                    self.end_command(false);
                    self.here_documents();
                }
                ')' if self.nested && self.depth == 0 => {
                    self.end_command(false);
                    return Some((self.script, self.at));
                }
                '(' | ')' => {
                    self.depth = match c {
                        '(' => self.depth + 1,
                        _ => self.depth.saturating_sub(1),
                    };
                    self.end_command(false);
                }
                '&' | ';' => {
                    self.next_if(c);
                    self.end_command(false);
                }
                c if c.is_whitespace() => self.end_word(),
                c => {
                    self.in_word = true;
                    self.word.push(c);
                }
            }
        }
        if self.nested {
            return None;
        }
        self.end_command(false);
        self.here_documents();
        Some((self.script, self.at))
    }

    /// Read a `$(…)` (or `<(…)`, `>(…)`) whose `(` was just read, to its
    /// closing `)`, as a shell reads it, keeping what it runs.
    fn substitution(&mut self) -> Option<()> {
        let start = self.at;
        let (_, end) = Reader::new(self.chars, start, true).read()?;
        self.at = end;
        self.current
            .inner
            .push(self.chars[start..end - 1].iter().collect());
        self.word.push_str(SUBSTITUTION);
        Some(())
    }

    /// Read a backtick substitution whose opening backtick was just read.
    fn backticks(&mut self) -> Option<()> {
        let mut inner = String::new();
        loop {
            match self.next()? {
                '`' => break,
                '\\' => inner.push(self.next()?),
                c => inner.push(c),
            }
        }
        self.current.inner.push(inner);
        self.word.push_str(SUBSTITUTION);
        Some(())
    }

    /// Read the delimiter of a here-document whose `<<` was just read; its
    /// body is read after the line it is on.
    fn here_document(&mut self, tabs: bool) -> Option<()> {
        while self.peek().is_some_and(|c| c == ' ' || c == '\t') {
            self.next();
        }
        let mut delimiter = String::new();
        while let Some(c) = self.peek() {
            if c.is_whitespace() || ";|&<>()".contains(c) {
                break;
            }
            self.next();
            if !"'\"\\".contains(c) {
                delimiter.push(c);
            }
        }
        if delimiter.is_empty() {
            return None;
        }
        self.current.stdin.get_or_insert_with(String::new);
        self.documents.push(HereDocument {
            command: self.script.commands.len(),
            delimiter,
            tabs,
        });
        Some(())
    }

    /// Read the bodies of the here-documents the line just ended opened.
    fn here_documents(&mut self) {
        for document in std::mem::take(&mut self.documents) {
            let mut body = String::new();
            while self.peek().is_some() {
                let mut line = String::new();
                while let Some(c) = self.next() {
                    if c == '\n' {
                        break;
                    }
                    line.push(c);
                }
                let ends = match document.tabs {
                    true => line.trim_start_matches('\t'),
                    false => line.as_str(),
                };
                if ends == document.delimiter {
                    break;
                }
                body.push_str(&line);
                body.push('\n');
            }
            if let Some(command) = self.script.commands.get_mut(document.command) {
                command
                    .stdin
                    .get_or_insert_with(String::new)
                    .push_str(&body);
            }
        }
    }

    fn end_word(&mut self) {
        if !std::mem::take(&mut self.in_word) {
            return;
        }
        let word = std::mem::take(&mut self.word);
        match self.pending.take() {
            Some(Redirect::Writes) => {
                if !word.chars().all(|c| c.is_ascii_digit() || c == '-') {
                    self.current.writes.push(word);
                }
            }
            Some(Redirect::Reads) => self.current.reads.push(word),
            Some(Redirect::HereString) => {
                let stdin = self.current.stdin.get_or_insert_with(String::new);
                stdin.push_str(&word);
                stdin.push('\n');
            }
            None => self.current.words.push(word),
        }
    }

    fn end_command(&mut self, piped_next: bool) {
        self.end_word();
        self.pending = None;
        let command = std::mem::take(&mut self.current);
        if !command.is_empty() {
            self.script.commands.push(command);
        }
        self.current.piped = piped_next;
    }

    /// Drop a file descriptor's number written against a redirection (`2>`).
    fn drop_descriptor(&mut self) {
        if self.in_word && self.word.chars().all(|c| c.is_ascii_digit()) {
            self.word.clear();
            self.in_word = false;
        }
    }
}
