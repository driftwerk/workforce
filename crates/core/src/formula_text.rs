//! Text cells of a CSV file, made safe to open in a spreadsheet.
//!
//! A CSV file has no cell types, so Excel, Sheets and LibreOffice may run any
//! text that starts like a formula. [`defuse`] follows OWASP's CSV-injection
//! guidance and puts a `'` in front of it. Typed formats such as `.xlsx` store
//! text as text and need none of this.
//!
//! `packages/rich/src/csv.ts` applies the same rule in the browser.

/// The characters that start a formula, with the full-width forms some locales
/// accept.
const FORMULA_STARTS: [char; 8] = ['=', '+', '-', '@', '＝', '＋', '－', '＠'];

/// Characters after which an importer may start a new cell, whatever the
/// quoting: Excel splits on `;` where the locale's decimal mark is a comma, and
/// then takes our mid-line quotes as text.
const CELL_BREAKS: [char; 4] = [';', '\t', '\r', '\n'];

/// `text` as a CSV cell no spreadsheet runs as a formula. Signed numbers and
/// phone numbers (`-12.50`, `+44 20 7946 0958`) hold nothing that can run, so
/// they come back as they are.
pub fn defuse(text: &str) -> String {
    pieces(text)
        .flat_map(|(first, piece)| [if may_run(first, piece) { "'" } else { "" }, piece])
        .collect()
}

/// Takes off the apostrophes [`defuse`] adds, for a reader of our own files.
/// Text that already had one in such a place loses it too.
pub fn restore(cell: &str) -> String {
    pieces(cell)
        .map(|(first, piece)| {
            piece
                .strip_prefix('\'')
                .filter(|text| may_run(first, text))
                .unwrap_or(piece)
        })
        .collect()
}

/// The parts of `text` that could each become a cell, with the break that ends
/// them, and whether each is the first.
fn pieces(text: &str) -> impl Iterator<Item = (bool, &str)> {
    text.split_inclusive(CELL_BREAKS)
        .enumerate()
        .map(|(i, piece)| (i == 0, piece))
}

/// After a break our quoting no longer holds: a `"` there can vanish, and the
/// next column can join on to a number and make it a formula.
fn may_run(first: bool, piece: &str) -> bool {
    let shown = piece
        .trim_end_matches(CELL_BREAKS)
        .trim_start_matches(|c: char| is_skipped(c) || (!first && c == '"'));
    (first && piece.starts_with(['\t', '\r', '\n']))
        || (shown.starts_with(FORMULA_STARTS) && !(first && is_signed_number(shown)))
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

    const RUNS: [&str; 20] = [
        "=1+1",
        "=HYPERLINK(\"https://example.com\",\"open\")",
        "+SUM(A1:A9)",
        "-2+3+cmd|' /C calc'!A0",
        "@SUM(1,2)",
        "\rtext",
        "\ntext",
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

    const BREAKS: [(&str, &str); 10] = [
        ("x;=1+1;", "x;'=1+1;"),
        ("x\t@SUM(1)", "x\t'@SUM(1)"),
        ("x\r\n=1+1", "x\r\n'=1+1"),
        ("x; -2+3", "x;' -2+3"),
        ("=1;=2", "'=1;'=2"),
        ("\t=1+1", "'\t'=1+1"),
        ("-1;-2;a=b", "-1;'-2;a=b"),
        ("x;\"=1+1;", "x;'\"=1+1;"),
        ("\"=1+1", "\"=1+1"),
        ("\t-5", "'\t'-5"),
    ];

    #[test]
    fn text_after_a_cell_break_cannot_run_either() {
        for (text, cell) in BREAKS {
            assert_eq!(defuse(text), cell, "{text:?}");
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
        for (text, _) in BREAKS {
            assert_eq!(restore(&defuse(text)), text, "{text:?}");
        }
        for text in ["", "plain", "-5", "'quoted'", "'-5"] {
            assert_eq!(restore(text), text, "{text:?}");
        }
    }
}
