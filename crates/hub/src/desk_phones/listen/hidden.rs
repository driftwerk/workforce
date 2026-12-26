//! An agent's answer as a phone hears it while it is written: with what the
//! kept answer hides hidden already. A secret can come in any number of
//! pieces, so what may still become part of one is held back until what
//! follows says it isn't, or the text ends.

/// How much of the text already told is kept to judge what follows by, and
/// how much of it, at least, once it is cut down.
const KEPT: usize = 4096;
const KEPT_AT_LEAST: usize = 1024;
/// How far back an opened secret marker is looked for its end.
const MARKER_WITHIN: usize = 512;
/// The longest word in capitals that may be part of an account number.
const CAPITALS: usize = 6;

/// `text` as the conversation keeps it and shows it.
pub(super) fn hidden(text: &str) -> String {
    crate::desk_surface::shown(&workforce_common::financial::scrubbed(text))
}

/// What more of an answer there is to tell.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum More {
    Text(String),
    /// What was told already reads differently now.
    Changed,
}

/// One stretch of an answer being written.
#[derive(Debug, Default)]
pub(super) struct Answer {
    /// As the agent wrote it, from a line not long before what is told last.
    raw: String,
    /// How much of `raw` is told.
    upto: usize,
    /// That much of it, as it was told.
    told: String,
}

impl Answer {
    /// The answer that reads `text` so far, and that as it is told; all of
    /// it when it is `whole`.
    pub(super) fn so_far(text: &str, whole: bool) -> (Self, String) {
        let upto = if whole { text.len() } else { settled(text) };
        let told = hidden(&text[..upto]);
        let mut answer = Self {
            raw: text.to_string(),
            upto,
            told: told.clone(),
        };
        answer.cut_down();
        (answer, told)
    }

    pub(super) fn goes_on(&mut self, text: &str) -> More {
        self.raw.push_str(text);
        self.tell(settled(&self.raw))
    }

    /// What was held back, now nothing more follows.
    pub(super) fn ends(&mut self) -> More {
        self.tell(self.raw.len())
    }

    fn tell(&mut self, upto: usize) -> More {
        if upto <= self.upto {
            return More::Text(String::new());
        }
        let now = hidden(&self.raw[..upto]);
        let more = now
            .strip_prefix(self.told.as_str())
            .map_or(More::Changed, |more| More::Text(more.to_string()));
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
        if let Some(line) = self.raw[..old].rfind('\n') {
            self.raw.drain(..=line);
            self.upto -= line + 1;
            self.told = hidden(&self.raw[..self.upto]);
        }
    }
}

/// How much of `raw` can be judged whatever follows it: all before the word
/// being written, and before the words ahead of it that may be one secret or
/// account number with it. Those are all in ASCII.
fn settled(raw: &str) -> usize {
    let mut upto = word_start(raw);
    loop {
        let before = raw[..upto].trim_end();
        let start = word_start(before);
        if start == before.len() || !may_go_on(&before[start..]) {
            break;
        }
        upto = start;
    }
    // Judged by what would be told: an end that is held back hasn't come.
    opened(&raw[..upto]).unwrap_or(upto)
}

/// Where the word `text` ends in starts; its end when it ends in none.
fn word_start(text: &str) -> usize {
    text.trim_end_matches(|c: char| c.is_ascii_graphic()).len()
}

/// Whether what follows `word` may be part of one secret or number with it:
/// the groups of a card or account number, and what comes before a token.
fn may_go_on(word: &str) -> bool {
    let is_capitals = || word.len() <= CAPITALS && word.bytes().all(|b| b.is_ascii_uppercase());
    word.bytes().any(|b| b.is_ascii_digit())
        || !word.bytes().any(|b| b.is_ascii_alphanumeric())
        || is_capitals()
        || ["bearer", "basic"]
            .iter()
            .any(|w| word.eq_ignore_ascii_case(w))
}

/// Where a private key or a secret's marker that hasn't ended starts.
fn opened(raw: &str) -> Option<usize> {
    let key = raw.rfind("-----BEGIN").filter(|at| {
        raw[*at..]
            .split_once("-----END")
            .is_none_or(|(_, end)| !end.contains("-----"))
    });
    let from = raw.ceil_char_boundary(raw.len().saturating_sub(MARKER_WITHIN));
    let marker = raw[from..]
        .rfind("[[")
        .map(|at| from + at)
        .filter(|at| !raw[*at..].contains("]]"));
    key.into_iter().chain(marker).min()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = concat!("ghp_", "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij1234");
    const IBAN: &str = "GB29 NWBK 6016 1331 9268 19";
    const CARD: &str = "4111 1111 1111 1111";

    /// What a phone reads of `text` once it came in `pieces`, and all it was
    /// told on the way.
    fn told<'a>(pieces: impl IntoIterator<Item = &'a str>) -> (String, String) {
        let mut answer = Answer::default();
        let mut whole = String::new();
        let (mut reads, mut heard) = (String::new(), String::new());
        let mut takes = |more: More, whole: &str| match more {
            More::Text(more) => {
                heard.push_str(&more);
                reads.push_str(&more);
            }
            More::Changed => {
                reads = Answer::so_far(whole, true).1;
                heard.push_str(&reads);
            }
        };
        for piece in pieces {
            whole.push_str(piece);
            takes(answer.goes_on(piece), &whole);
        }
        takes(answer.ends(), &whole);
        (reads, heard)
    }

    fn letters(text: &str) -> impl Iterator<Item = &str> {
        text.split("").filter(|c| !c.is_empty())
    }

    #[test]
    fn a_secret_that_comes_in_pieces_is_never_told_and_the_rest_reads_as_kept() {
        let pem = concat!(
            "-----BEGIN RSA PRIVATE ",
            "KEY-----\nMIIabcdefghijkl\nmnopqrstuvwxyz\n-----END RSA PRIVATE KEY-----"
        );
        for (secret, part) in [
            (KEY, "ABCDEFGH"),
            (IBAN, "1331"),
            ("gb29 nwbk 6016 1331 9268 19", "1331"),
            (CARD, "4111"),
            (concat!("Bearer ", "abcdef0123456789abcdef0123"), "abcdef01"),
            (pem, "MIIabc"),
        ] {
            let text = format!("It is out. Use {secret} for it, and tell Ada when it works.\nBye!");
            let (reads, heard) = told(letters(&text));
            assert_eq!(reads, hidden(&text));
            assert!(!heard.contains(part), "{secret}: {heard}");
            assert!(heard.starts_with("It is out. Use "), "{heard}");
        }
    }

    #[test]
    fn plain_words_are_told_as_each_is_done_in_any_script() {
        let mut answer = Answer::default();
        assert_eq!(answer.goes_on("The build"), More::Text("The ".into()));
        assert_eq!(answer.goes_on(" is gre"), More::Text("build is ".into()));
        assert_eq!(answer.goes_on("en at 5"), More::Text("green at ".into()));
        assert_eq!(answer.goes_on(" pm. "), More::Text("5 pm. ".into()));
        assert_eq!(answer.goes_on("完成了"), More::Text("完成了".into()));
        assert_eq!(answer.ends(), More::Text(String::new()));
    }

    #[test]
    fn an_answer_joined_part_way_holds_back_what_isnt_done_and_goes_on_from_it() {
        let (mut answer, told) = Answer::so_far(&format!("Use {}", &KEY[..12]), false);
        assert_eq!(told, "Use ");
        assert_eq!(answer.goes_on(&KEY[12..]), More::Text(String::new()));
        let More::Text(rest) = answer.goes_on(" now, please") else {
            panic!("nothing told before changed");
        };
        assert!(rest.starts_with("[REDACTED"), "{rest}");
        assert_eq!(Answer::so_far("All done", true).1, "All done");
    }

    #[test]
    fn a_long_answer_keeps_little_of_itself_and_reads_the_same() {
        let text = "A line of it, that says nothing much at all.\n".repeat(1_000);
        let mut answer = Answer::default();
        let told: String = text
            .split_inclusive(' ')
            .map(|word| match answer.goes_on(word) {
                More::Text(more) => more,
                More::Changed => panic!("nothing in it changes"),
            })
            .collect();
        assert!(answer.raw.len() <= KEPT + 64, "{}", answer.raw.len());
        let More::Text(rest) = answer.ends() else {
            panic!("nothing in it changes");
        };
        assert_eq!(told + &rest, text);
    }
}
