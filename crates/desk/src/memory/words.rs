//! What a person typed, and whether a text holds it: each word starts a
//! word of the text, whatever the case, the accents and the marks between,
//! as Desk's own search box reads names (`groups/matchName.ts` there).
//!
//! The text itself is read for this, not the indexes: Postgres keeps a path
//! or a ticket's key as words of its own making, and the search index finds
//! a passage by any one of the words.

use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

/// The words of `text`, as they are compared.
pub fn words_of(text: &str) -> Vec<String> {
    let plain: String = text
        .nfkd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase();
    plain
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether each word of `q` starts a word of `text`; never for no words.
pub fn has_words(q: &str, text: &str) -> bool {
    let (asked, held) = (words_of(q), words_of(text));
    !asked.is_empty()
        && asked
            .iter()
            .all(|w| held.iter().any(|h| h.starts_with(w.as_str())))
}

/// Whether the words of `q` are all of `name`'s, in its order.
pub fn names_all(q: &str, name: &str) -> bool {
    words_of(q) == words_of(name)
}

/// Words that follow one another; the last may be only the start of one.
#[derive(Debug, Clone, PartialEq)]
struct Run {
    words: Vec<String>,
    start: bool,
}

impl Run {
    fn in_text(&self, text: &[String]) -> bool {
        let Some((last, before)) = self.words.split_last() else {
            return true;
        };
        text.windows(self.words.len()).any(|w| {
            w[..before.len()] == *before
                && if self.start {
                    w[before.len()].starts_with(last.as_str())
                } else {
                    w[before.len()] == *last
                }
        })
    }
}

/// One side of an `or`: all of `all`, none of `none`.
#[derive(Debug, Clone, Default, PartialEq)]
struct Side {
    all: Vec<Run>,
    none: Vec<Run>,
}

/// A search as it was typed.
#[derive(Debug, Clone, PartialEq)]
pub struct Typed {
    sides: Vec<Side>,
    /// It uses the search's own syntax: a phrase in quotes, a `-word` to
    /// leave out, an `or`.
    written: bool,
    /// Its words without the marks that syntax would read.
    plain: String,
    /// A `to_tsquery` of `plain`, each word as far as it is typed.
    starts: Vec<String>,
}

impl Typed {
    pub fn of(q: &str) -> Self {
        let mut sides = vec![Side::default()];
        let mut written = false;
        let mut plain: Vec<&str> = Vec::new();
        let mut starts = Vec::new();
        // Every other piece is inside quotes, if they are closed.
        let quotes = q.matches('"').count() / 2 * 2;
        let mut leave_out = false;
        for (i, piece) in q.splitn(quotes + 1, '"').enumerate() {
            if i % 2 == 1 {
                let words = words_of(piece);
                if !words.is_empty() {
                    written = true;
                    let side = sides.last_mut().expect("never empty");
                    let runs = if leave_out {
                        &mut side.none
                    } else {
                        &mut side.all
                    };
                    runs.push(Run {
                        words,
                        start: false,
                    });
                }
                continue;
            }
            leave_out = false;
            let mut tokens = piece.split_whitespace().peekable();
            while let Some(token) = tokens.next() {
                // `-"a phrase"`
                leave_out = token == "-" && tokens.peek().is_none() && piece.ends_with('-');
                // Between two sides; at an end, a word still being typed.
                let side = sides.last().expect("never empty");
                let ending = i == quotes && tokens.peek().is_none();
                if token.eq_ignore_ascii_case("or") && *side != Side::default() && !ending {
                    written = true;
                    sides.push(Side::default());
                    continue;
                }
                let bare = token.trim_start_matches('-');
                let words = words_of(bare);
                let side = sides.last_mut().expect("never empty");
                if token.len() == bare.len() + 1 && bare.starts_with(char::is_alphanumeric) {
                    written = true;
                    side.none.push(Run {
                        words,
                        start: false,
                    });
                    continue;
                }
                if !words.is_empty() {
                    plain.push(bare);
                }
                // A word with a mark after it is typed to its end: `C++` is
                // no start of `cargo`.
                let ended = !bare.ends_with(char::is_alphanumeric);
                let last = words.len().saturating_sub(1);
                let asked = bare
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|w| !w.is_empty());
                starts.extend(asked.enumerate().map(|(i, w)| {
                    let end = if ended && i == last { "" } else { ":*" };
                    format!("{}{end}", w.to_lowercase())
                }));
                side.all
                    .extend(words.into_iter().enumerate().map(|(i, w)| Run {
                        words: vec![w],
                        start: !(ended && i == last),
                    }));
            }
        }
        Self {
            sides,
            written,
            plain: plain.join(" "),
            starts,
        }
    }

    /// Whether `text` holds what was typed: all of its words. Never for a
    /// search with no words to find.
    pub fn in_text(&self, text: &str) -> bool {
        let text = words_of(text);
        self.sides.iter().any(|s| {
            !s.all.is_empty()
                && s.all.iter().all(|r| r.in_text(&text))
                && !s.none.iter().any(|r| r.in_text(&text))
        })
    }

    /// What Postgres is asked for `q`, this search as typed: its words, less
    /// the marks its own syntax would read, and a `to_tsquery` of their
    /// starts; `q` itself where it is written in that syntax.
    pub fn keyword<'a>(&'a self, q: &'a str) -> (&'a str, Option<String>) {
        if self.written {
            (q, None)
        } else {
            let starts = (!self.starts.is_empty()).then(|| self.starts.join(" & "));
            (&self.plain, starts)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn holds(q: &str, text: &str) -> bool {
        Typed::of(q).in_text(text)
    }

    #[test]
    fn each_word_typed_starts_a_word_of_the_text() {
        for (q, text) in [
            ("Northwind Checklist", "The checklists for NORTHWIND."),
            ("checklist northwind", "Northwind go-live checklist"),
            ("dw-1389 log", "DW-1389 login"),
            ("1389", "See DW-1389."),
            ("board.rs", "crates/desk/src/board.rs"),
            ("cafe", "The Café list"),
            ("cargo --release", "cargo build --release"),
            ("acme - launch", "Acme's launch"),
            ("C++", "Written in C++."),
            ("launch?", "before the launch"),
        ] {
            assert!(holds(q, text), "{q} in {text}");
        }
        for (q, text) in [
            ("northwind checklist", "The Northwind contract"),
            ("list", "The checklist"),
            ("acme - launch", "Acme's contract"),
            ("C++", "cargo"),
            ("", "anything"),
            ("++ -", "anything"),
        ] {
            assert!(!holds(q, text), "{q} in {text}");
        }
    }

    #[test]
    fn the_searchs_own_syntax_is_kept_to() {
        assert!(holds("\"go live\" list", "the go-live list"));
        assert!(!holds("\"go live\"", "live, then go"));
        assert!(!holds("\"go live\"", "the go liveness"));
        assert!(holds("acme -contract", "Acme's launch"));
        assert!(!holds("acme -contract", "Acme's contract"));
        assert!(!holds("acme -\"go live\"", "Acme go live"));
        assert!(holds("acme -\"go live\"", "Acme live"));
        assert!(!holds("-contract", "Acme's launch"));
        assert!(holds("zebra or acme", "Acme's launch"));
        assert!(!holds("zebra or acme", "launch"));
        assert!(holds("acme or", "Acme's orders"));
        assert!(!holds("acme or", "Acme's launch"));
        // A quote not closed yet is typed on the way to one.
        assert!(holds("\"go li", "go live"));
    }

    #[test]
    fn postgres_is_asked_for_the_words_and_their_starts() {
        let asked = |q: &str| {
            let t = Typed::of(q);
            let (words, starts) = t.keyword(q);
            (words.to_string(), starts)
        };
        assert_eq!(
            asked("acme - launch"),
            ("acme launch".into(), Some("acme:* & launch:*".into()))
        );
        assert_eq!(asked("acme -launch"), ("acme -launch".into(), None));
        assert_eq!(asked("\"go live\""), ("\"go live\"".into(), None));
        assert_eq!(asked("C++"), ("C++".into(), Some("c".into())));
        assert_eq!(asked("++"), (String::new(), None));
    }
}
