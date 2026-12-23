//! Text cells of a CSV file, made safe to open in a spreadsheet.
//!
//! A CSV file has no cell types, so Excel, Sheets and LibreOffice may run any
//! text that starts like a formula. [`defuse`] follows OWASP's CSV-injection
//! guidance and puts a `'` in front of it. Typed formats such as `.xlsx` store
//! text as text and need none of this.
//!
//! `packages/rich/src/csv.ts` applies the same rule in the browser.

use std::borrow::Cow;

/// The characters that start a formula, with the full-width forms some locales
/// accept.
const FORMULA_STARTS: [char; 8] = ['=', '+', '-', '@', '＝', '＋', '－', '＠'];

/// `text` as a CSV cell no spreadsheet runs as a formula. Signed numbers and
/// phone numbers (`-12.50`, `+44 20 7946 0958`) hold nothing that can run, so
/// they come back as they are.
pub fn defuse(text: &str) -> Cow<'_, str> {
    if may_run(text) {
        Cow::Owned(format!("'{text}"))
    } else {
        Cow::Borrowed(text)
    }
}

/// The text [`defuse`] was given, for a reader of our own files.
pub fn restore(cell: &str) -> &str {
    cell.strip_prefix('\'')
        .filter(|text| may_run(text))
        .unwrap_or(cell)
}

fn may_run(text: &str) -> bool {
    let shown = text.trim_start_matches(is_skipped);
    text.starts_with(['\t', '\r', '\n'])
        || (shown.starts_with(FORMULA_STARTS) && !is_signed_number(shown))
}

/// Characters an importer may drop before it looks for a formula.
fn is_skipped(c: char) -> bool {
    c.is_whitespace() || c.is_control() || matches!(c, '\u{200b}' | '\u{feff}')
}

/// A sign followed only by digits and the marks numbers and phone numbers are
/// written with. A second sign makes it a sum (`+1-555-0100`), so it isn't one.
fn is_signed_number(text: &str) -> bool {
    text.strip_prefix(['+', '-'])
        .is_some_and(|number| number.chars().all(is_number_char) || is_scientific(number))
}

fn is_number_char(c: char) -> bool {
    c.is_ascii_digit()
        || matches!(
            c,
            ' ' | '\u{a0}' | '\u{202f}' | '.' | ',' | '(' | ')' | '%' | '$' | '£' | '€' | '¥'
        )
}

fn is_scientific(number: &str) -> bool {
    number
        .split_once(['e', 'E'])
        .is_some_and(|(mantissa, exponent)| {
            let power = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
            mantissa.contains(|c: char| c.is_ascii_digit())
                && mantissa.chars().all(|c| c.is_ascii_digit() || c == '.')
                && !power.is_empty()
                && power.chars().all(|c| c.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNS: [&str; 22] = [
        "=1+1",
        "=HYPERLINK(\"https://example.com\",\"open\")",
        "+SUM(A1:A9)",
        "-2+3+cmd|' /C calc'!A0",
        "@SUM(1,2)",
        "\t=1+1",
        "\rtext",
        "\ntext",
        "\t-5",
        "  =1+1",
        "\u{feff}=1+1",
        "\u{200b}@SUM(1)",
        "\0=1+1",
        "＝1+1",
        "＋1",
        "－1",
        "＠SUM(1)",
        "+1-555-0100",
        "- a list item",
        "-inf",
        "+E5",
        "-1:2",
    ];

    const LEFT_ALONE: [&str; 25] = [
        "",
        "plain",
        "a=b",
        "a@example.com",
        "2026-12-23",
        "020 7946 0958",
        "-",
        "-5",
        "+5",
        "-12.50",
        " -12.50",
        "-1,234.50",
        "-1.234,50",
        "-1\u{a0}234,50",
        "-5%",
        "-£5.00",
        "-1.5e-7",
        "+1E5",
        "+447700900123",
        "+44 7700 900123",
        "+44 (0)20 7946 0958",
        "+1 (555) 0100",
        "+1.555.0100",
        "'quoted'",
        "'=1+1",
    ];

    #[test]
    fn text_that_could_run_gets_an_apostrophe() {
        for text in RUNS {
            assert_eq!(defuse(text), format!("'{text}"), "{text:?}");
        }
    }

    #[test]
    fn numbers_phone_numbers_and_ordinary_text_are_left_alone() {
        for text in LEFT_ALONE {
            assert_eq!(defuse(text), text, "{text:?}");
        }
    }

    #[test]
    fn a_defused_cell_is_not_defused_again() {
        for text in RUNS {
            let cell = defuse(text);
            assert_eq!(defuse(&cell), cell, "{text:?}");
        }
    }

    #[test]
    fn restore_gives_back_what_was_defused() {
        for text in RUNS {
            assert_eq!(restore(&defuse(text)), text, "{text:?}");
        }
        for text in ["", "plain", "-5", "'quoted'", "'-5"] {
            assert_eq!(restore(text), text, "{text:?}");
        }
    }
}
