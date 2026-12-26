//! What a boss conversation's turn is given of the per-turn context parts
//! that can grow without end: each held to a size, and where the rest is
//! read whole. The person's words and Desk's promises are never among them.

use workforce_common::text::truncate_str;

/// Where a boss told only the rich blocks' names reads their syntax: each
/// tool it may be offered, and how the prompt says to call it.
pub(crate) const RICH_GUIDES: [(&str, &str); 2] = [
    ("crew.read", "crew.read (rich_output: true)"),
    (crate::desk_crew::rich::NAME, crate::desk_crew::rich::NAME),
];

/// The most of a recalled memory's text a turn is given.
pub(crate) const MEMORY_SHOWN: usize = 500;
/// The tool that reads a memory whole.
pub(crate) const MEMORY_TOOL: &str = "memory";
pub(crate) const MEMORY_MORE: &str =
    "\n(A memory ending in … is cut short: memory with action recall gives it whole.)";

/// The most of a day's notes a turn is given: their newest end.
pub(crate) const DAY_SHOWN: usize = 2_000;
/// The tool that reads a day's notes whole.
pub(crate) const NOTES_TOOL: &str = "notes";
pub(crate) const DAY_MORE: &str = "notes with action read_daily and its date reads the whole day";

/// `text` whole while it is `most` bytes or less, else its first `most`
/// bytes and an ellipsis.
pub(crate) fn head(text: &str, most: usize) -> String {
    match text.len() <= most {
        true => text.to_string(),
        false => format!("{}…", truncate_str(text, most)),
    }
}

/// `text` whole while it is `most` bytes or less, else its end within
/// `most` bytes from its first whole line there (or mid-line, when that end
/// has none), said to be its end and that `whole` reads it.
pub(crate) fn newest(text: &str, most: usize, whole: &str) -> String {
    if text.len() <= most {
        return text.to_string();
    }
    let from = (text.len() - most..text.len())
        .find(|at| text.is_char_boundary(*at))
        .unwrap_or(text.len());
    let start = text[from..]
        .trim_end_matches('\n')
        .find('\n')
        .map_or(from, |at| from + at + 1);
    format!(
        "(its last {} of {} characters: {whole})\n{}",
        text[start..].chars().count(),
        text.chars().count(),
        &text[start..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_memory_is_given_whole_or_its_first_bytes() {
        assert_eq!(head("short", 10), "short");
        assert_eq!(head("a longer memory", 8), "a longer…");
        assert_eq!(head("eight  \n", 7), "eight  …");
    }

    #[test]
    fn a_day_is_given_from_the_first_whole_line_of_its_newest_end() {
        assert_eq!(newest("one\ntwo\n", 20, "read it"), "one\ntwo\n");
        let day = "first note\nsecond note\nthird note\n";
        assert_eq!(
            newest(day, 20, "read it"),
            format!(
                "(its last 11 of {} characters: read it)\nthird note\n",
                day.len()
            )
        );
        let one_line = "x".repeat(50);
        assert_eq!(
            newest(&one_line, 20, "read it"),
            format!(
                "(its last 20 of 50 characters: read it)\n{}",
                "x".repeat(20)
            )
        );
        let long_last = format!("first\n{}\n", "y".repeat(40));
        assert_eq!(
            newest(&long_last, 20, "read it"),
            format!(
                "(its last 20 of 47 characters: read it)\n{}\n",
                "y".repeat(19)
            ),
            "a last line longer than the hold is given from mid-line"
        );
        let wide = "é".repeat(30);
        assert_eq!(
            newest(&wide, 21, "read it"),
            format!(
                "(its last 10 of 30 characters: read it)\n{}",
                "é".repeat(10)
            )
        );
    }
}
