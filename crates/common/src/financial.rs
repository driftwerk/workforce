//! Bank and financial identifiers in text (DW-974): IBANs, payment card
//! numbers, UK sort codes and account numbers. Each is found by a strict,
//! validated rule (an IBAN's country length and mod-97 check, a card's
//! network and Luhn check, a sort code or account number only beside its
//! words), and masked the way the bank connector shows an account: its last
//! four (`•••• 1234`), a sort code as `••-••-••`. Masking is idempotent: no
//! masked form is found again.
//!
//! Balances and transactions are not found here: what makes them the
//! person's is where they came from (a private connector, a run that read
//! one), which `workforce_agent::personal` decides.

use std::borrow::Cow;

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;

/// What an identifier is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Iban,
    CardNumber,
    BankAccount,
    SortCode,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Iban => "IBAN",
            Kind::CardNumber => "CARD_NUMBER",
            Kind::BankAccount => "BANK_ACCOUNT",
            Kind::SortCode => "SORT_CODE",
        }
    }

    fn of_label(label: &str) -> Self {
        match label {
            "IBAN" => Kind::Iban,
            "CARD_NUMBER" => Kind::CardNumber,
            "SORT_CODE" => Kind::SortCode,
            _ => Kind::BankAccount,
        }
    }
}

/// One identifier found in a text, by byte offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finding {
    pub start: usize,
    pub end: usize,
    pub kind: Kind,
}

/// How deep [`mask_json`] walks.
const JSON_DEPTH: u8 = 32;

/// The fewest digits any identifier holds: text with fewer holds none.
const FEWEST_DIGITS: usize = 6;

/// The longest an IBAN is written: 34 characters, with spaces between.
const IBAN_WRITTEN: usize = 67;

/// IBAN lengths by country (the ISO 13616 registry).
const IBAN_LENGTHS: &[(&str, usize)] = &[
    ("AD", 24),
    ("AE", 23),
    ("AL", 28),
    ("AT", 20),
    ("AZ", 28),
    ("BA", 20),
    ("BE", 16),
    ("BG", 22),
    ("BH", 22),
    ("BI", 27),
    ("BR", 29),
    ("BY", 28),
    ("CH", 21),
    ("CR", 22),
    ("CY", 28),
    ("CZ", 24),
    ("DE", 22),
    ("DJ", 27),
    ("DK", 18),
    ("DO", 28),
    ("EE", 20),
    ("EG", 29),
    ("ES", 24),
    ("FI", 18),
    ("FK", 18),
    ("FO", 18),
    ("FR", 27),
    ("GB", 22),
    ("GE", 22),
    ("GI", 23),
    ("GL", 18),
    ("GR", 27),
    ("GT", 28),
    ("HN", 28),
    ("HR", 21),
    ("HU", 28),
    ("IE", 22),
    ("IL", 23),
    ("IQ", 23),
    ("IS", 26),
    ("IT", 27),
    ("JO", 30),
    ("KW", 30),
    ("KZ", 20),
    ("LB", 28),
    ("LC", 32),
    ("LI", 21),
    ("LT", 20),
    ("LU", 20),
    ("LV", 21),
    ("LY", 25),
    ("MC", 27),
    ("MD", 24),
    ("ME", 22),
    ("MK", 19),
    ("MN", 20),
    ("MR", 27),
    ("MT", 31),
    ("MU", 30),
    ("NI", 28),
    ("NL", 18),
    ("NO", 15),
    ("OM", 23),
    ("PK", 24),
    ("PL", 28),
    ("PS", 29),
    ("PT", 25),
    ("QA", 29),
    ("RO", 24),
    ("RS", 22),
    ("RU", 33),
    ("SA", 24),
    ("SC", 31),
    ("SD", 18),
    ("SE", 24),
    ("SI", 19),
    ("SK", 24),
    ("SM", 27),
    ("SO", 23),
    ("ST", 25),
    ("SV", 28),
    ("TL", 23),
    ("TN", 24),
    ("TR", 26),
    ("UA", 29),
    ("VA", 22),
    ("VG", 24),
    ("XK", 20),
    ("YE", 30),
];

/// JSON keys whose value is an identifier, compared lower-cased with only
/// their letters and digits.
const IDENTIFIER_KEYS: &[&str] = &[
    "iban",
    "bban",
    "accountnumber",
    "accountno",
    "acctno",
    "acctnumber",
    "sortcode",
    "cardnumber",
    "pan",
    "primaryaccountnumber",
    "routingnumber",
];

static IBAN_HEAD: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\b[A-Za-z]{2}[0-9]{2}").expect("iban regex"));

static DIGIT_RUN: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\b[0-9]+(?:[ -][0-9]+)*\b").expect("digit-run regex"));

static SORT_CODE_WORDS: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\bsort[ -]?code\b[^0-9\n]{0,24}?\b([0-9]{2}[- ]?[0-9]{2}[- ]?[0-9]{2})\b")
        .expect("sort-code regex")
});

static ACCOUNT_WORDS: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?:account\s*(?:number|no\.?|num|#)|acc(?:t|ount)?\s*no\.?|acct|a/c|routing\s*(?:number|no\.?)|aba)(?:\b|\s|:)[^0-9\n]{0,24}?\b([0-9](?:[ -]?[0-9]){5,16})\b",
    )
    .expect("account regex")
});

static SORT_CODE_WITH_ACCOUNT: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\b([0-9]{2}(?:-[0-9]{2}-| [0-9]{2} )[0-9]{2})[ \t,;:/|]{1,4}([0-9]{8})\b")
        .expect("sort-code-with-account regex")
});

/// Every identifier in `text`, in no particular order; overlapping ones
/// are merged when masked.
pub fn findings(text: &str) -> Vec<Finding> {
    if !enough_digits(text) {
        return Vec::new();
    }
    ibans(text)
        .chain(cards(text))
        .chain(captured(&SORT_CODE_WITH_ACCOUNT, text, 1, Kind::SortCode))
        .chain(captured(
            &SORT_CODE_WITH_ACCOUNT,
            text,
            2,
            Kind::BankAccount,
        ))
        .chain(captured(&SORT_CODE_WORDS, text, 1, Kind::SortCode))
        .chain(
            captured(&ACCOUNT_WORDS, text, 1, Kind::BankAccount)
                .filter(|f| !not_a_bank(text, f) && !DATE.is_match(&text[f.start..f.end])),
        )
        .collect()
}

/// Whether `text` holds an identifier.
pub fn contains(text: &str) -> bool {
    !findings(text).is_empty()
}

/// Every identifier's span with its label, for a redactor that merges them
/// with spans of its own ([`crate::redact::replace_spans`]).
pub fn spans(text: &str) -> Vec<(usize, usize, &'static str)> {
    findings(text)
        .into_iter()
        .map(|f| (f.start, f.end, f.kind.label()))
        .collect()
}

/// `text` with every identifier masked: its last four, a sort code as
/// `••-••-••`.
pub fn mask(text: &str) -> Cow<'_, str> {
    let found = spans(text);
    match found.is_empty() {
        true => Cow::Borrowed(text),
        false => Cow::Owned(crate::redact::replace_spans(text, found, |span, label| {
            masked(Kind::of_label(label), span)
        })),
    }
}

/// [`mask`] as an owned string, for callers that rewrite with a function.
pub fn masked_text(text: &str) -> String {
    mask(text).into_owned()
}

/// `text` as a store keeps it: its secrets redacted
/// ([`crate::redact::redact_secrets`]) and its identifiers masked.
pub fn scrubbed(text: &str) -> String {
    masked_text(&crate::redact::redact_secrets(text))
}

/// `value` with every identifier masked in place: in every string, and the
/// whole of any string or number under a key that names one (a connector's
/// `account_number`, carried bare). Whether anything changed.
pub fn mask_json(value: &mut Value) -> bool {
    mask_json_at(value, JSON_DEPTH)
}

fn mask_json_at(value: &mut Value, depth: u8) -> bool {
    match value {
        Value::Object(map) if depth > 0 => map.iter_mut().fold(false, |acc, (key, v)| {
            let changed = match identifier_key(key) {
                Some(kind) => mask_whole(kind, v, depth - 1),
                None => mask_json_at(v, depth - 1),
            };
            changed || acc
        }),
        Value::Array(items) if depth > 0 => items
            .iter_mut()
            .fold(false, |acc, v| mask_json_at(v, depth - 1) || acc),
        _ => crate::redact::map_json_strings(value, 0, &masked_text),
    }
}

/// The kind of identifier a JSON `key` names.
fn identifier_key(key: &str) -> Option<Kind> {
    let bare: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let kind = match bare.as_str() {
        "iban" => Kind::Iban,
        "sortcode" => Kind::SortCode,
        "cardnumber" | "pan" | "primaryaccountnumber" => Kind::CardNumber,
        _ => Kind::BankAccount,
    };
    IDENTIFIER_KEYS.contains(&bare.as_str()).then_some(kind)
}

/// Masks `value`, held under a key naming `kind`, whole; a value already
/// masked, or with too few digits to be one, is left. A list or object
/// there is masked through, each of its values whole.
fn mask_whole(kind: Kind, value: &mut Value, depth: u8) -> bool {
    let raw = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Array(items) if depth > 0 => {
            return items
                .iter_mut()
                .fold(false, |acc, v| mask_whole(kind, v, depth - 1) || acc)
        }
        Value::Object(map) if depth > 0 => {
            return map
                .values_mut()
                .fold(false, |acc, v| mask_whole(kind, v, depth - 1) || acc)
        }
        _ => return false,
    };
    let digits = raw.chars().filter(char::is_ascii_digit).count();
    if raw.contains('•') || digits < 4 {
        return false;
    }
    *value = Value::String(masked(kind, &raw));
    true
}

/// What `span`, an identifier of `kind`, is shown as.
fn masked(kind: Kind, span: &str) -> String {
    match kind {
        Kind::SortCode => "••-••-••".to_string(),
        _ => {
            let tail: Vec<char> = span.chars().filter(char::is_ascii_alphanumeric).collect();
            let tail: String = tail[tail.len().saturating_sub(4)..].iter().collect();
            format!("•••• {tail}")
        }
    }
}

fn enough_digits(text: &str) -> bool {
    text.bytes()
        .filter(u8::is_ascii_digit)
        .nth(FEWEST_DIGITS - 1)
        .is_some()
}

/// Providers whose account numbers are no bank's: an account number after
/// one of their names ("AWS account no. 123456789012") is left.
static NOT_A_BANK: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(?:aws|amazon|gcp|google|azure|cloud|stripe)\W+(?:\w+\W+)?$")
        .expect("provider regex")
});

/// Whether `found`, an account number, follows a provider's name.
fn not_a_bank(text: &str, found: &Finding) -> bool {
    let head = &text[..found.start];
    let keyword = ACCOUNT_KEYWORD
        .find_iter(head)
        .last()
        .map_or(0, |k| k.start());
    NOT_A_BANK.is_match(&head[..keyword])
}

/// A date written with hyphens or spaces, which an account number after its
/// word never is ("acct opened 2026-12-22").
static DATE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^(?:[0-9]{4}[- ][0-9]{2}[- ][0-9]{2}|[0-9]{2}[- ][0-9]{2}[- ][0-9]{4})$")
        .expect("date regex")
});

static ACCOUNT_KEYWORD: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(?:account|acc|acct|a/c|routing|aba)\b").expect("keyword regex")
});

fn captured<'a>(
    regex: &'a Regex,
    text: &'a str,
    group: usize,
    kind: Kind,
) -> impl Iterator<Item = Finding> + 'a {
    regex.captures_iter(text).filter_map(move |caps| {
        caps.get(group).map(|m| Finding {
            start: m.start(),
            end: m.end(),
            kind,
        })
    })
}

fn ibans(text: &str) -> impl Iterator<Item = Finding> + '_ {
    IBAN_HEAD
        .find_iter(text)
        .filter_map(move |head| iban_at(text, head.start()))
}

/// The IBAN starting at `start`, when the country's length of characters
/// there (single spaces allowed between them) ends on a boundary, is mostly
/// digits after its check digits (as every country's account part is, and
/// no run of words), and passes the mod-97 check.
fn iban_at(text: &str, start: usize) -> Option<Finding> {
    let length = iban_length(text, start)?;
    let (compact, end) = iban_compact(text, start, length)?;
    let bounded = !text[end..]
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    let mostly_digits =
        |bban: &str| bban.bytes().filter(u8::is_ascii_digit).count() * 2 >= bban.len();
    (compact.len() == length && bounded && mostly_digits(&compact[4..]) && mod97(&compact))
        .then_some(Finding {
            start,
            end,
            kind: Kind::Iban,
        })
}

/// How long an IBAN of the country `text` names at `start` is.
fn iban_length(text: &str, start: usize) -> Option<usize> {
    let country = text[start..start + 2].to_ascii_uppercase();
    IBAN_LENGTHS
        .iter()
        .find(|(c, _)| *c == country)
        .map(|(_, length)| *length)
}

/// The characters of an IBAN of `length` starting at `start`, as many as
/// `text` has, and where they end; `None` when it says something else.
fn iban_compact(text: &str, start: usize, length: usize) -> Option<(String, usize)> {
    let mut compact = String::with_capacity(length);
    let mut end = start;
    let mut spaced = false;
    for (i, c) in text[start..].char_indices() {
        if compact.len() == length {
            break;
        }
        match c {
            ' ' if !spaced && !compact.is_empty() => spaced = true,
            c if c.is_ascii_alphanumeric() => {
                compact.push(c.to_ascii_uppercase());
                end = start + i + 1;
                spaced = false;
            }
            _ => return None,
        }
    }
    Some((compact, end))
}

/// Where the IBAN starts that `text` ends in the middle of, if in one: what
/// follows may complete it.
pub(crate) fn iban_begun(text: &str) -> Option<usize> {
    let from = text.ceil_char_boundary(text.len().saturating_sub(IBAN_WRITTEN));
    let heads = std::iter::successors(IBAN_HEAD.find_at(text, from), |head| {
        IBAN_HEAD.find_at(text, head.end())
    });
    heads.map(|head| head.start()).find(|&start| {
        iban_length(text, start).is_some_and(|length| {
            iban_compact(text, start, length).is_some_and(|(compact, _)| {
                let letters = compact[4..].bytes().filter(u8::is_ascii_alphabetic).count();
                compact.len() < length && letters * 2 <= length - 4
            })
        })
    })
}

fn mod97(iban: &str) -> bool {
    let (head, tail) = iban.split_at(4);
    tail.chars()
        .chain(head.chars())
        .try_fold(0u32, |acc, c| match c.to_digit(36) {
            Some(d) if d >= 10 => Some((acc * 100 + d) % 97),
            Some(d) => Some((acc * 10 + d) % 97),
            None => None,
        })
        == Some(1)
}

fn cards(text: &str) -> impl Iterator<Item = Finding> + '_ {
    DIGIT_RUN
        .find_iter(text)
        .flat_map(move |run| card_in(run.as_str(), run.start()))
}

/// The card numbers in one run of digit groups starting at `offset`: the
/// longest stretch of whole groups that is one, then the rest of the run. A
/// stretch of more than one group is a card only when every group is
/// printed as cards are (3 to 6 digits), so a row of figures is never one.
fn card_in(run: &str, offset: usize) -> Vec<Finding> {
    let groups: Vec<(usize, usize)> = run
        .split([' ', '-'])
        .scan(0usize, |at, group| {
            let span = (*at, *at + group.len());
            *at += group.len() + 1;
            Some(span)
        })
        .collect();
    let card_at = |from: usize| {
        let stretches = groups[from..]
            .iter()
            .scan(0usize, |digits, (s, e)| {
                *digits += e - s;
                (*digits <= 19).then_some(*digits)
            })
            .enumerate()
            .map(|(n, digits)| (from + n, digits))
            .collect::<Vec<_>>();
        stretches
            .into_iter()
            .rev()
            .filter(|&(to, digits)| (13..=19).contains(&digits) && printed(&groups[from..=to]))
            .map(|(to, _)| to)
            .find(|&to| {
                let digits: String = run[groups[from].0..groups[to].1]
                    .chars()
                    .filter(char::is_ascii_digit)
                    .collect();
                is_card(&digits)
            })
    };
    let mut found = Vec::new();
    let mut from = 0;
    while from < groups.len() {
        match card_at(from) {
            Some(to) => {
                found.push(Finding {
                    start: offset + groups[from].0,
                    end: offset + groups[to].1,
                    kind: Kind::CardNumber,
                });
                from = to + 1;
            }
            None => from += 1,
        }
    }
    found
}

/// Whether `groups` are printed as a card number is: one run, or groups of
/// 3 to 6 digits.
fn printed(groups: &[(usize, usize)]) -> bool {
    groups.len() == 1 || groups.iter().all(|(s, e)| (3..=6).contains(&(e - s)))
}

fn is_card(digits: &str) -> bool {
    network_allows(digits) && luhn(digits)
}

fn network_allows(digits: &str) -> bool {
    let len = digits.len();
    let prefix = |n: usize| digits[..n].parse::<u32>().unwrap_or(0);
    match digits.as_bytes()[0] {
        b'4' => matches!(len, 13 | 16 | 19),
        b'5' => match prefix(2) {
            51..=55 => len == 16,
            50 | 56..=59 => len >= 13,
            _ => false,
        },
        b'2' => (2221..=2720).contains(&prefix(4)) && len == 16,
        b'3' => match prefix(2) {
            34 | 37 => len == 15,
            36 | 38 | 39 => len >= 14,
            30 => (300..=305).contains(&prefix(3)) && len >= 14,
            35 => (3528..=3589).contains(&prefix(4)) && len >= 16,
            _ => false,
        },
        b'6' => {
            len >= 13
                && (prefix(4) == 6011
                    || prefix(2) == 62
                    || prefix(2) == 65
                    || (644..=649).contains(&prefix(3))
                    || matches!(prefix(4), 6304 | 6759 | 6761..=6763))
        }
        _ => false,
    }
}

fn luhn(digits: &str) -> bool {
    digits
        .bytes()
        .rev()
        .enumerate()
        .map(|(i, b)| {
            let d = u32::from(b - b'0');
            match i % 2 {
                1 if d * 2 > 9 => d * 2 - 9,
                1 => d * 2,
                _ => d,
            }
        })
        .sum::<u32>()
        % 10
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const IBAN: &str = "GB82 WEST 1234 5698 7654 32";
    const VISA: &str = "4111 1111 1111 1111";

    fn kinds(text: &str) -> Vec<Kind> {
        let mut found: Vec<Kind> = findings(text).into_iter().map(|f| f.kind).collect();
        found.sort_by_key(|k| k.label());
        found
    }

    #[test]
    fn ibans_are_found_spaced_compact_and_in_lower_case() {
        for text in [
            format!("pay {IBAN} today"),
            "pay GB82WEST12345698765432.".to_string(),
            "iban: gb82 west 1234 5698 7654 32 and more".to_string(),
            "DE89 3704 0044 0532 0130 00".to_string(),
            "MT84 MALT 0110 0001 2345 MTLC AST0 01S".to_string(),
            "QA58DOHB00001234567890ABCDEFG".to_string(),
            "SC18 SSCB 1101 0000 0000 0000 1497 USD".to_string(),
            "MU17BOMM0101101030300200000MUR".to_string(),
            "LC55HEMM000100010012001200023015".to_string(),
            "BR1800360305000010009795493C1".to_string(),
        ] {
            assert_eq!(kinds(&text), vec![Kind::Iban], "{text}");
        }
        assert_eq!(mask(&format!("pay {IBAN} today")), "pay •••• 5432 today");
    }

    #[test]
    fn an_iban_failing_its_check_or_its_length_is_not_one() {
        assert!(!contains("GB82 WEST 1234 5698 7654 33"));
        assert!(!contains("GB82 WEST 1234 5698 7654"));
        assert!(!contains("GB82WEST123456987654321"));
        assert!(!contains("ZZ82 WEST 1234 5698 7654 32"));
    }

    #[test]
    fn card_numbers_need_a_network_and_luhn() {
        for text in [
            format!("card {VISA} please"),
            "4111-1111-1111-1111".to_string(),
            "5555555555554444".to_string(),
            "amex 3782 822463 10005".to_string(),
        ] {
            assert_eq!(kinds(&text), vec![Kind::CardNumber], "{text}");
        }
        assert!(!contains("4111 1111 1111 1112"));
        assert!(!contains("9111 1111 1111 1111"));
        assert_eq!(mask(&format!("{VISA} 12/27")), "•••• 1111 12/27");
    }

    #[test]
    fn a_card_followed_by_more_digits_is_still_found() {
        assert_eq!(
            mask("card 4111 1111 1111 1111 2027 exp"),
            "card •••• 1111 2027 exp"
        );
    }

    #[test]
    fn sort_codes_and_accounts_need_their_words_or_each_other() {
        assert_eq!(
            mask("sort code 12-34-56, account number 12345678"),
            "sort code ••-••-••, account number •••• 5678"
        );
        assert_eq!(mask("12-34-56 12345678"), "••-••-•• •••• 5678");
        assert_eq!(mask("Acct: 0012345678"), "Acct: •••• 5678");
        assert_eq!(mask("a/c no. 87654321"), "a/c no. •••• 4321");
        assert_eq!(mask("routing number 021000021"), "routing number •••• 0021");
        assert!(!contains("met on 12-05-24 at 10:30"));
        assert!(!contains("the account was 123 days old"));
        assert_eq!(
            mask("customer account number 55512345"),
            "customer account number •••• 2345",
            "only a cloud provider's account is passed over"
        );
    }

    #[test]
    fn ordinary_numbers_are_never_identifiers() {
        for text in [
            "id 3f2b8c1e-9a4d-4e6b-8f1a-2c3d4e5f6a7b",
            "commit 6181bbf69a1c2e3d4b5a6978877665544332211f",
            "at 1766400000 or 1766400000123 ms",
            "ts 1766400000.123456",
            "call +44 20 7946 0958 or 07700 900123",
            "order ORD-123456789 shipped",
            "on 2026-12-22, 12/05/2024 and 12-05-24",
            "version 1.2.3456789",
            "total £1,234.56 due",
            "the account •••• 1234 and ••-••-••",
            "1234567890123456",
            "AWS account 123456789012 and account ID 123456789012",
            "AWS account no. 123456789012, arn:aws:iam::123456789012:role/deploy",
            "call +44 7911 123456",
            "order 4111111111111112 shipped",
            "scores 4 12 30 2025 1100 7 82 today",
            "no92 out cat for to who the",
            "acct opened 2026-12-22 and closed 22-12-2026",
        ] {
            assert!(findings(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn digits_and_letters_beyond_ascii_are_never_read_as_identifiers() {
        for text in [
            "\u{212A}A12 3456 7890 1234 5678 90",
            "\u{0664}\u{0661}\u{0661}\u{0661}\u{0661}\u{0661}\u{0661}\u{0661}",
            "card \u{FF14}\u{FF11}\u{FF11}\u{FF11} 1111 1111 1111",
        ] {
            assert!(findings(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn a_long_run_of_figures_is_read_in_linear_time() {
        let figures = "12 ".repeat(200_000);
        let started = std::time::Instant::now();
        assert!(findings(&figures).is_empty());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn masking_is_idempotent() {
        let text = format!("{IBAN}, {VISA}, sort code 12-34-56 account no 12345678");
        let once = mask(&text).into_owned();
        assert_eq!(mask(&once), once);
        assert!(!contains(&once));
    }

    #[test]
    fn json_is_masked_by_leaf_and_by_key() {
        let mut value = json!({
            "note": format!("to {IBAN}"),
            "account_number": 12345678,
            "sortCode": "12-34-56",
            "nested": [{ "iban": "GB82WEST12345698765432" }],
            "routing_number": ["021000021", { "primary": 87654321 }],
            "number": "•••• 1234",
            "amount": 1234.56,
        });
        assert!(mask_json(&mut value));
        assert_eq!(
            value,
            json!({
                "note": "to •••• 5432",
                "account_number": "•••• 5678",
                "sortCode": "••-••-••",
                "nested": [{ "iban": "•••• 5432" }],
                "routing_number": ["•••• 0021", { "primary": "•••• 4321" }],
                "number": "•••• 1234",
                "amount": 1234.56,
            })
        );
        assert!(!mask_json(&mut value));
    }

    #[test]
    fn a_secret_beside_an_identifier_is_redacted_and_the_identifier_masked() {
        let token = concat!("ghp_AB", "CDEFGHIJKLMNOPQRSTUVWXYZabcdefghij1234");
        let text = crate::redact::redact_secrets(&format!("{token} {IBAN}"));
        assert_eq!(mask(&text), "[REDACTED GITHUB_PAT] •••• 5432");
    }
}
