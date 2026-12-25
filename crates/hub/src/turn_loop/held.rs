//! What a boss conversation's turn is given of the per-turn context parts
//! that can grow without end: each held to a size, and where the rest is
//! read whole. The person's words and Desk's promises are never among them.

use workforce_common::text::truncate_with_ellipsis;

/// The tool that gives the rich blocks' whole syntax, for a turn told only
/// their names.
pub(crate) const RICH_GUIDE: &str = "crew.rich_output";

/// Where a boss told only the rich blocks' names reads their syntax: each
/// tool it may be offered, and how the prompt says to call it.
pub(crate) const RICH_GUIDES: [(&str, &str); 2] = [
    ("crew.read", "crew.read (rich_output: true)"),
    (RICH_GUIDE, RICH_GUIDE),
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

/// The most of the Desk work digest a turn is given: its first lines.
pub(crate) const DESK_WORK_SHOWN: usize = 4_000;
/// The tool that gives the Desk work whole.
pub(crate) const DESK_WORK_TOOL: &str = "desk_work.overview";
pub(crate) const DESK_WORK_MORE: &str =
    "(More of it is left out: desk_work.overview gives it all.)";

/// `text` whole while it is `most` bytes or less, else its first `most`
/// bytes and an ellipsis.
pub(crate) fn head(text: &str, most: usize) -> String {
    match text.len() <= most {
        true => text.to_string(),
        false => truncate_with_ellipsis(text, most),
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
    let start = text[from..].find('\n').map_or(from, |at| from + at + 1);
    format!(
        "(its last {} of {} characters: {whole})\n{}",
        text.len() - start,
        text.len(),
        &text[start..]
    )
}

/// `text` whole while it is `most` bytes or less, else its first lines
/// within `most` bytes, never ending inside a fenced block, and `more`.
pub(crate) fn first_lines(text: &str, most: usize, more: &str) -> String {
    if text.len() <= most {
        return text.to_string();
    }
    let cut = text
        .split_inclusive('\n')
        .scan((0, false), |(end, fenced), line| {
            *end += line.len();
            *fenced ^= line.trim_start().starts_with("```");
            Some((*end, *fenced))
        })
        .take_while(|(end, _)| *end <= most)
        .filter(|(_, fenced)| !fenced)
        .map(|(end, _)| end)
        .last()
        .unwrap_or(0);
    format!("{}{more}", &text[..cut])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_memory_is_given_whole_or_its_first_bytes() {
        assert_eq!(head("short", 10), "short");
        assert_eq!(head("a longer memory", 8), "a longer…");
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
        let wide = "é".repeat(30);
        assert!(newest(&wide, 21, "read it").ends_with(&"é".repeat(10)));
    }

    #[test]
    fn a_digest_keeps_its_first_lines_and_never_ends_in_a_fence() {
        assert_eq!(first_lines("a\nb\n", 10, "MORE"), "a\nb\n");
        assert_eq!(
            first_lines("one\ntwo\nthree\n", 9, "MORE"),
            "one\ntwo\nMORE"
        );
        let fenced = "intro\n```\nline\nline\n```\nafter\n";
        assert_eq!(first_lines(fenced, 20, "MORE"), "intro\nMORE");
        assert_eq!(
            first_lines(fenced, 26, "MORE"),
            "intro\n```\nline\nline\n```\nMORE"
        );
        assert_eq!(first_lines("a very long first line\n", 5, "MORE"), "MORE");
    }
}
