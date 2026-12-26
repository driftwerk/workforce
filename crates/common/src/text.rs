/// Truncate a string to at most `max_bytes` bytes, rounding down to a valid
/// UTF-8 char boundary. This avoids panics when slicing strings that contain
/// multi-byte characters.
pub fn truncate_str(s: &str, max_bytes: usize) -> &str {
    if max_bytes >= s.len() {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Trim and truncate to at most `max_bytes` bytes (UTF-8 boundary aware),
/// appending a single ellipsis character when the input was truncated.
/// Returns an empty string when the trimmed input is empty.
pub fn truncate_with_ellipsis(s: &str, max_bytes: usize) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= max_bytes {
        trimmed.to_string()
    } else {
        format!("{}…", truncate_str(trimmed, max_bytes))
    }
}

/// A stable hash of `text`, for telling later whether text kept elsewhere
/// is still the same: the first 8 bytes of its blake3 digest.
pub fn text_hash(text: &str) -> u64 {
    let digest = blake3::hash(text.as_bytes());
    u64::from_le_bytes(digest.as_bytes()[..8].try_into().expect("8 of 32 bytes"))
}

/// Plain text from HTML: `<script>`/`<style>` bodies are dropped, block tags
/// (`br`, `p`, `div`, `li`, `tr`, headings) become line breaks and other tags
/// spaces, common entities are decoded, and whitespace runs collapse to one
/// newline or space.
pub fn html_to_text(html: &str) -> String {
    collapse_whitespace(&decode_entities(&strip_tags(html)))
}

const BLOCK_TAGS: &[&str] = &[
    "br", "p", "div", "li", "tr", "h1", "h2", "h3", "h4", "h5", "h6",
];

const RAW_TEXT_TAGS: &[&str] = &["script", "style"];

const ENTITIES: &[(&str, &str)] = &[
    ("&amp;", "&"),
    ("&lt;", "<"),
    ("&gt;", ">"),
    ("&quot;", "\""),
    ("&#39;", "'"),
    ("&apos;", "'"),
    ("&nbsp;", " "),
];

fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut resume = 0;
    for (i, c) in html.char_indices() {
        if i < resume {
            continue;
        }
        let rest = &html[i..];
        if c != '<' || !opens_tag(rest) {
            out.push(c);
            continue;
        }
        let tag_end = rest.find('>').map_or(rest.len(), |gt| gt + 1);
        let closing = rest[1..].starts_with('/');
        let name = tag_name(&rest[1..tag_end]);
        let skip = match RAW_TEXT_TAGS.iter().find(|t| t.eq_ignore_ascii_case(name)) {
            Some(raw) if !closing => raw_text_end(rest, tag_end, raw),
            _ => tag_end,
        };
        let is_block = BLOCK_TAGS.iter().any(|t| t.eq_ignore_ascii_case(name));
        out.push(if is_block { '\n' } else { ' ' });
        resume = i + skip;
    }
    out
}

fn opens_tag(rest: &str) -> bool {
    rest[1..]
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '/' || c == '!')
}

fn tag_name(tag: &str) -> &str {
    let name = tag.trim_start_matches('/');
    let len = name
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(name.len());
    &name[..len]
}

/// Byte offset in `rest` just past the `</name>` closing a raw-text element
/// whose opening tag ends at `from`, or the end of `rest` when it is unclosed.
/// The match starts on an ASCII `<`, so it always lands on a char boundary.
fn raw_text_end(rest: &str, from: usize, name: &str) -> usize {
    let close = format!("</{name}");
    rest.as_bytes()[from..]
        .windows(close.len())
        .position(|w| w.eq_ignore_ascii_case(close.as_bytes()))
        .map_or(rest.len(), |j| {
            let after = from + j;
            rest[after..]
                .find('>')
                .map_or(rest.len(), |gt| after + gt + 1)
        })
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        match ENTITIES.iter().find(|(entity, _)| tail.starts_with(entity)) {
            Some((entity, decoded)) => {
                out.push_str(decoded);
                rest = &tail[entity.len()..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending: Option<char> = None;
    for c in text.chars() {
        if c.is_whitespace() {
            pending = Some(match (pending, c) {
                (Some('\n'), _) | (_, '\n') => '\n',
                _ => ' ',
            });
            continue;
        }
        if let Some(gap) = pending.take().filter(|_| !out.is_empty()) {
            out.push(gap);
        }
        out.push(c);
    }
    out
}

/// Escape a dynamic string for embedding inside a double-quoted GraphQL
/// string literal: backslash first, then quote, then `\uXXXX` for controls.
/// Weaviate rejects the whole query when a value holds a control character.
pub fn graphql_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// `bytes` as people read a size, rounded up so a size over a limit never
/// reads as the limit: "500 B", "1.5 KB", "7.3 MB", "100 MB".
pub fn format_size(bytes: u64) -> String {
    let (value, unit) = match bytes {
        b if b < 1024 => return format!("{b} B"),
        b if b < 1024 * 1024 => (b as f64 / 1024.0, "KB"),
        b => (b as f64 / (1024.0 * 1024.0), "MB"),
    };
    let tenths = (value * 10.0).ceil() / 10.0;
    match tenths.fract() == 0.0 {
        true => format!("{tenths:.0} {unit}"),
        false => format!("{tenths:.1} {unit}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphql_escape_handles_backslash_quote_and_controls() {
        let bs = '\u{5c}';
        assert_eq!(graphql_escape("plain"), "plain");
        assert_eq!(graphql_escape("say \"hi\""), format!("say {bs}\"hi{bs}\""));
        assert_eq!(graphql_escape(&format!("a{bs}b")), format!("a{bs}{bs}b"));
        assert_eq!(graphql_escape("a\u{1F}b"), format!("a{bs}u001Fb"));
        assert_eq!(graphql_escape("a\nb"), format!("a{bs}u000Ab"));
    }

    #[test]
    fn truncate_str_short_input_unchanged() {
        assert_eq!(truncate_str("hello", 10), "hello");
    }

    #[test]
    fn truncate_str_respects_char_boundary() {
        // "héllo" is 6 bytes (é = 2 bytes); a max of 2 bytes must back off
        // to 1 to avoid splitting the multi-byte character.
        assert_eq!(truncate_str("héllo", 2), "h");
    }

    #[test]
    fn truncate_with_ellipsis_short_input_no_ellipsis() {
        assert_eq!(truncate_with_ellipsis("hello", 10), "hello");
    }

    #[test]
    fn truncate_with_ellipsis_appends_when_truncated() {
        assert_eq!(truncate_with_ellipsis("hello world", 5), "hello…");
    }

    #[test]
    fn truncate_with_ellipsis_trims_whitespace() {
        assert_eq!(truncate_with_ellipsis("  hello  ", 10), "hello");
    }

    #[test]
    fn truncate_with_ellipsis_empty_input() {
        assert_eq!(truncate_with_ellipsis("   ", 10), "");
    }

    #[test]
    fn html_to_text_strips_tags() {
        assert_eq!(html_to_text("<p>Hello <b>World</b></p>"), "Hello World");
    }

    #[test]
    fn html_to_text_strips_script_and_style() {
        let text =
            html_to_text("<p>Before</p><script>alert('x')</script><STYLE>.x{}</STYLE><p>After</p>");
        assert_eq!(text, "Before\nAfter");
    }

    #[test]
    fn html_to_text_decodes_entities() {
        assert_eq!(
            html_to_text("Tom &amp; Jerry &lt;3 &quot;friends&quot;"),
            "Tom & Jerry <3 \"friends\""
        );
    }

    #[test]
    fn html_to_text_decodes_each_entity_once() {
        assert_eq!(
            html_to_text("&amp;lt;b&amp;gt; &unknown;"),
            "&lt;b&gt; &unknown;"
        );
    }

    #[test]
    fn html_to_text_separates_adjacent_block_tags() {
        assert_eq!(html_to_text("<p>Hello</p><p>World</p>"), "Hello\nWorld");
        assert_eq!(html_to_text("<td>a</td><td>b</td>"), "a b");
        assert_eq!(html_to_text("<pre>x</pre><pre>y</pre>"), "x y");
    }

    #[test]
    fn html_to_text_breaks_lines_at_br() {
        assert_eq!(
            html_to_text("one<br>two<BR/>three<br />four"),
            "one\ntwo\nthree\nfour"
        );
    }

    #[test]
    fn html_to_text_collapses_whitespace_runs() {
        assert_eq!(html_to_text("  a \t\n\n b  <div> c </div>  "), "a\nb\nc");
    }

    #[test]
    fn html_to_text_keeps_a_bare_less_than_sign() {
        assert_eq!(html_to_text("a < b and c > d"), "a < b and c > d");
    }

    #[test]
    fn html_to_text_handles_case_changing_multibyte_input() {
        assert_eq!(
            html_to_text("İ<b>bold</b> café<SCRIPT>İ()</SCRIPT>İ"),
            "İ bold café İ"
        );
    }

    #[test]
    fn html_to_text_drops_an_unclosed_script_to_the_end() {
        assert_eq!(html_to_text("keep<script>never()"), "keep");
    }

    #[test]
    fn sizes_read_as_people_read_them_and_never_down_to_a_limit() {
        assert_eq!(format_size(500), "500 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(1_572_864), "1.5 MB");
        assert_eq!(format_size(100 * 1024 * 1024), "100 MB");
        assert_eq!(format_size(7_654_321), "7.3 MB");
        assert_eq!(format_size(3 * 1024 * 1024 + 1), "3.1 MB");
    }
}
