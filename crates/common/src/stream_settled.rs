//! A streamed text told word by word, with what is hidden of it hidden
//! before any of it is told. A secret can come in any number of pieces, so
//! what may still become part of one waits until what follows says it isn't,
//! or the text ends; ordinary words go out as each is done.
//!
//! [`crate::stream_redact`] gives the same promise by keeping a fixed
//! stretch back, for a surface that is edited every so often; this is for
//! one that is read, or heard, as it is written.

use crate::financial;
use crate::stream_redact::MARKER_OPEN;

/// How much of the text already told is kept to judge what follows by, and
/// how much of it once it is cut down.
const KEPT: usize = 2048;
const KEPT_AT_LEAST: usize = 512;
/// How far back a secret's marker is looked for its end.
const MARKER_WITHIN: usize = 512;
/// How a private key begins and ends, each followed by its kind.
const KEY_BEGINS: &str = "-----BEGIN";
const KEY_ENDS: &str = "-----END";
const KEY_KINDS: [&str; 5] = [
    " PRIVATE KEY-----",
    " RSA PRIVATE KEY-----",
    " EC PRIVATE KEY-----",
    " DSA PRIVATE KEY-----",
    " OPENSSH PRIVATE KEY-----",
];

/// What more of a text there is to tell.
#[derive(Debug, PartialEq, Eq)]
pub enum More {
    Text(String),
    /// What was told already reads differently now: this is how it reads
    /// from there on.
    Changed(String),
}

impl More {
    /// What to tell a reader whose text is only ever added to.
    pub fn into_text(self) -> String {
        match self {
            Self::Text(more) | Self::Changed(more) => more,
        }
    }
}

/// One stretch of a text being written, told as `hide` shows it.
#[derive(Debug, Clone)]
pub struct Settled {
    hide: fn(&str) -> String,
    /// As it was written, from not long before what is told last.
    raw: String,
    /// How much of `raw` is told.
    upto: usize,
    /// That much of it, as it was told.
    told: String,
}

impl Settled {
    pub fn new(hide: fn(&str) -> String) -> Self {
        Self {
            hide,
            raw: String::new(),
            upto: 0,
            told: String::new(),
        }
    }

    /// The text that reads `text` so far, and what is told of it by then.
    pub fn so_far(hide: fn(&str) -> String, text: &str) -> (Self, String) {
        let upto = settled(text);
        let told = hide(&text[..upto]);
        let mut so_far = Self {
            hide,
            raw: text.to_string(),
            upto,
            told: told.clone(),
        };
        so_far.cut_down();
        (so_far, told)
    }

    pub fn goes_on(&mut self, text: &str) -> More {
        self.raw.push_str(text);
        self.tell(settled(&self.raw))
    }

    /// What waited, now nothing more follows.
    pub fn ends(&mut self) -> More {
        self.tell(self.raw.len())
    }

    /// What waits, as it was written.
    pub fn waiting(&self) -> &str {
        &self.raw[self.upto..]
    }

    fn tell(&mut self, upto: usize) -> More {
        if upto <= self.upto {
            return More::Text(String::new());
        }
        let now = (self.hide)(&self.raw[..upto]);
        let same = common_prefix(&self.told, &now);
        let rest = now[same..].to_string();
        let more = match same == self.told.len() {
            true => More::Text(rest),
            false => More::Changed(rest),
        };
        self.upto = upto;
        self.told = now;
        self.cut_down();
        more
    }

    fn cut_down(&mut self) {
        if self.upto <= KEPT {
            return;
        }
        let old = self.raw.floor_char_boundary(self.upto - KEPT_AT_LEAST);
        self.raw.drain(..old);
        self.upto -= old;
        self.told = (self.hide)(&self.raw[..self.upto]);
    }
}

/// How many bytes `a` and `b` begin with alike, in whole characters.
fn common_prefix(a: &str, b: &str) -> usize {
    let alike = a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b).count();
    b.floor_char_boundary(alike)
}

/// How much of `raw` can be judged whatever follows it: all before the word
/// being written, and before what ahead of it may be one secret or number
/// with it. Judged by what would be told: an end that waits hasn't come.
fn settled(raw: &str) -> usize {
    std::iter::successors(Some(word_start(raw)), |upto| unfinished(&raw[..*upto]))
        .last()
        .unwrap_or_default()
}

/// Where what `text` ends in the middle of starts, if in anything.
fn unfinished(text: &str) -> Option<usize> {
    [
        token(text),
        number(text),
        financial::iban_begun(text),
        private_key(text),
        marker(text),
    ]
    .into_iter()
    .flatten()
    .min()
}

/// Where the word `text` ends in starts; its end when it ends in none.
/// Secrets and numbers are all in ASCII.
fn word_start(text: &str) -> usize {
    text.trim_end_matches(|c: char| c.is_ascii_graphic()).len()
}

/// The word that says a token follows it, when `text` ends in one.
fn token(text: &str) -> Option<usize> {
    let words = text.trim_end();
    ["Bearer", "Basic"]
        .iter()
        .find_map(|word| words.strip_suffix(word))
        .map(str::len)
}

/// Where the groups of digits on its last line that `text` ends in start: a
/// card or account number is written on one line.
fn number(text: &str) -> Option<usize> {
    let line = text.rfind('\n').map_or(0, |end| end + 1);
    let (mut upto, mut starts) = (text.len(), None);
    loop {
        let before = text[line..upto].trim_end();
        let word = &before[word_start(before)..];
        let has_digits = word.bytes().any(|b| b.is_ascii_digit());
        let has_letters = word.bytes().any(|b| b.is_ascii_alphabetic());
        if word.is_empty() || has_letters && !has_digits {
            return starts;
        }
        upto = line + before.len() - word.len();
        if has_digits {
            starts = Some(upto);
        }
    }
}

/// Where a private key that hasn't ended starts.
fn private_key(text: &str) -> Option<usize> {
    let past_kind = |at: usize| {
        let kind = KEY_KINDS.iter().find(|kind| text[at..].starts_with(**kind));
        kind.map(|kind| at + kind.len())
    };
    let mut done = 0;
    while let Some(at) = text[done..].find(KEY_BEGINS).map(|at| done + at) {
        let named = at + KEY_BEGINS.len();
        let past = match past_kind(named) {
            Some(body) => text[body..]
                .match_indices(KEY_ENDS)
                .find_map(|(end, _)| past_kind(body + end + KEY_ENDS.len())),
            None => {
                let mut kinds = KEY_KINDS.iter();
                (!kinds.any(|kind| kind.starts_with(&text[named..]))).then_some(named)
            }
        };
        match past {
            Some(past) => done = past,
            None => return Some(at),
        }
    }
    None
}

/// Where a secret's marker that hasn't ended starts.
fn marker(text: &str) -> Option<usize> {
    let from = text.ceil_char_boundary(text.len().saturating_sub(MARKER_WITHIN));
    text[from..]
        .match_indices("[[")
        .map(|(at, _)| from + at)
        .find(|at| {
            let marker = &text[*at..];
            let may_be = marker.starts_with(MARKER_OPEN) || MARKER_OPEN.starts_with(marker);
            may_be && !marker.contains("]]")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::financial::scrubbed;

    const KEY: &str = concat!("ghp_", "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij1234");

    fn hide(text: &str) -> String {
        crate::secret_marker::render_markers_as_preview(&scrubbed(text))
    }

    /// What is heard of `text` in all, told in pieces of `size` characters.
    fn heard(text: &str, size: usize) -> String {
        let mut settled = Settled::new(hide);
        let letters: Vec<char> = text.chars().collect();
        let takes = |more| match more {
            More::Text(more) => more,
            More::Changed(_) => panic!("told too soon: {text}"),
        };
        let told: String = letters
            .chunks(size)
            .map(|piece| takes(settled.goes_on(&piece.iter().collect::<String>())))
            .collect();
        told + &takes(settled.ends())
    }

    fn told(settled: &mut Settled, text: &str) -> String {
        match settled.goes_on(text) {
            More::Text(more) => more,
            More::Changed(more) => panic!("changed: {more}"),
        }
    }

    #[test]
    fn a_text_in_pieces_reads_as_it_does_whole() {
        let body = "MIIabcdefghijkl\nmnopqrstuvwxyz\n".repeat(200);
        let pem = |kind: &str| {
            let of = |end: &str| format!("-----{end} {kind}PRIVATE {}", "KEY-----");
            format!("{}\n{body}{}", of("BEGIN"), of("END"))
        };
        let token = "abcdEFGH1234abcdEFGH1234abcdEFGH1234abcd";
        let marker = format!("[[secret:{} type=GITHUB_PAT preview=***]]", "0".repeat(32));
        for secret in [
            KEY.to_string(),
            format!("é{KEY}"),
            pem("RSA "),
            format!("{} and {}", pem(""), pem("EC ")),
            marker,
            "[[secret:github_token]]".into(),
            format!("Bearer {token}"),
            format!("'Bearer\n  {token}'"),
            format!("Basic    {token}"),
            format!("password: {token}"),
            format!("password:\n  \"{token}\""),
            format!("api key = {token}"),
            "GB29 NWBK 6016 1331 9268 19".into(),
            "gb29 nwbk 6016 1331 9268 19".into(),
            "MT84 MALT 0110 0001 2345 MTLC AST0 01S".into(),
            "mt84 malt 0110 0001 2345 mtlc ast0 01s".into(),
            "ie29 aibk 9311 5212 3456 78".into(),
            "4111 1111 1111 1111".into(),
            "4111-1111-1111-1111".into(),
            "2025 2026 4111 1111 1111 1111 2027".into(),
            "sort code 12-34-56 account number 12345678".into(),
            "sort code: 12 34 56, account 12345678".into(),
            "12-34-56 | 12345678".into(),
            "account number is 1234 5678".into(),
        ] {
            let text = format!("It is out. Use {secret} for it, and tell Ada.\nBye!");
            for size in [1, 2, 3, 5, 7, 11, 40] {
                assert_eq!(heard(&text, size), hide(&text), "in {size}s");
            }
        }
    }

    #[test]
    fn plain_words_are_told_as_each_is_done_in_any_script() {
        let mut settled = Settled::new(hide);
        for (written, more) in [
            ("The build", "The "),
            (" is gre", "build is "),
            ("en at 5", "green at "),
            (" pm. ", "5 pm. "),
            ("完成了", "完成了"),
            ("\nOK, NATO said on it: ", "\nOK, NATO said on it: "),
            ("if [[ -f x ", "if [[ -f x "),
        ] {
            assert_eq!(told(&mut settled, written), more);
        }
        assert_eq!(settled.ends(), More::Text(String::new()));
    }

    #[test]
    fn a_table_of_numbers_and_a_certificate_are_told_line_by_line() {
        let mut settled = Settled::new(hide);
        assert_eq!(told(&mut settled, "| 1200 | 34 |\n"), "| 1200 | 34 |\n");
        assert_eq!(told(&mut settled, "| 1300 | 35 |\n"), "| 1300 | 35 |\n");
        let cert = "-----BEGIN CERTIFICATE-----\nMIIabc\n";
        assert_eq!(told(&mut settled, cert), cert);
    }

    #[test]
    fn a_text_joined_part_way_waits_with_what_isnt_done_and_goes_on_from_it() {
        let (mut settled, so_far) = Settled::so_far(hide, &format!("Use {}", &KEY[..12]));
        assert_eq!(so_far, "Use ");
        assert_eq!(settled.waiting(), &KEY[..12]);
        assert_eq!(told(&mut settled, &KEY[12..]), "");
        let rest = told(&mut settled, " now, please");
        assert_eq!(rest, "[REDACTED GITHUB_PAT] now, ");
        assert_eq!(settled.waiting(), "please");
    }

    #[test]
    fn what_was_told_and_reads_differently_goes_on_from_where_it_does() {
        let hide = |text: &str| text.replace("so far", "by now");
        let mut settled = Settled::new(hide);
        assert_eq!(told(&mut settled, "Done so "), "Done so ");
        let more = settled.goes_on("far. ");
        assert_eq!(more, More::Changed("by now. ".into()));
    }

    /// An unbroken line, in a script with spaces and in one without.
    #[test]
    fn a_long_text_keeps_little_of_itself_and_reads_the_same() {
        for (piece, times) in [
            ("words and ", 10_000),
            ("完成了", 5_000),
            ("a line.\n", 5_000),
        ] {
            let mut settled = Settled::new(hide);
            let mut all = String::new();
            for _ in 0..times {
                all += &told(&mut settled, piece);
                assert!(settled.raw.len() <= KEPT + piece.len());
            }
            let More::Text(rest) = settled.ends() else {
                panic!("nothing in it changes");
            };
            assert_eq!(all + &rest, piece.repeat(times));
        }
    }
}
