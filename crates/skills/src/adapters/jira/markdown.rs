//! Render agent-authored markdown into Atlassian Document Format (ADF).
//!
//! Jira REST v3 requires `description` and comment `body` fields to be ADF
//! JSON. Our agents emit markdown by convention (matching Linear, Slack,
//! GitHub, and our own SKILL.md files), so this module parses their markdown
//! and builds ADF nodes for the subset they use. A construct with no ADF
//! equivalent here keeps its words as plain text: nothing is dropped.

use std::collections::HashSet;
use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, RefDefs, Tag, TagEnd};
use serde_json::{json, Value};
use tracing::warn;

/// Task lists and maths stay off, so `[x]` and `$x$` arrive as plain text.
const PARSE_OPTIONS: Options = Options::ENABLE_STRIKETHROUGH
    .union(Options::ENABLE_TABLES)
    .union(Options::ENABLE_FOOTNOTES);

/// Convert a markdown string into an ADF document.
///
/// Empty or whitespace-only input yields an empty doc. Any input that survives
/// parsing always produces a valid `{type:"doc", version:1, content:[...]}`
/// structure — even if the parser state goes off the rails internally, the
/// function falls back to wrapping the original text in a single paragraph so
/// the Jira request still succeeds.
pub(super) fn markdown_to_adf(s: &str) -> Value {
    if s.trim().is_empty() {
        return empty_doc();
    }

    let mut events = Parser::new_ext(s, PARSE_OPTIONS).into_offset_iter();

    let mut visitor = Visitor::new(s);
    for (event, range) in events.by_ref() {
        visitor.handle(event, range);
    }
    visitor.keep_unused_definitions(events.reference_definitions());
    visitor.finish()
}

fn empty_doc() -> Value {
    json!({ "type": "doc", "version": 1, "content": [] })
}

/// The parser keeps only the first definition of a label. Blanking the ones
/// it kept and reading again finds the repeats, at their offsets in `source`.
fn repeated_definitions(source: &str, first: &RefDefs) -> Vec<Range<usize>> {
    let mut text = source.to_string();
    let mut found: Vec<Range<usize>> = first.iter().map(|(_, d)| d.span.clone()).collect();
    let kept = found.len();
    let mut blanked = 0;
    while blanked < found.len() {
        for span in &found[blanked..] {
            let blank: String = text[span.clone()]
                .bytes()
                .map(|b| if b == b'\n' { '\n' } else { ' ' })
                .collect();
            text.replace_range(span.clone(), &blank);
        }
        blanked = found.len();
        let parser = Parser::new_ext(&text, PARSE_OPTIONS);
        found.extend(
            parser
                .reference_definitions()
                .iter()
                .map(|(_, d)| d.span.clone()),
        );
    }
    found.split_off(kept)
}

/// ADF rejects repeated marks of one type on a node (nested same-type
/// emphasis, an image inside a link); keep the first of each type.
fn dedup_marks(marks: &[Value]) -> Vec<Value> {
    let mut seen: Vec<&str> = Vec::new();
    marks
        .iter()
        .filter(|m| {
            let ty = m["type"].as_str().unwrap_or("");
            let fresh = !seen.contains(&ty);
            if fresh {
                seen.push(ty);
            }
            fresh
        })
        .cloned()
        .collect()
}

fn fallback_doc(original: &str) -> Value {
    json!({
        "type": "doc",
        "version": 1,
        "content": [{
            "type": "paragraph",
            "content": [{ "type": "text", "text": original }]
        }]
    })
}

#[derive(Clone, Debug, PartialEq)]
enum BlockKind {
    Doc,
    Paragraph,
    /// Auto-opened paragraph used to wrap inline content in places where ADF
    /// requires a block parent (tight list items). Closed automatically at
    /// block-level transitions.
    ImplicitParagraph,
    Heading {
        level: u32,
    },
    BlockQuote,
    /// A quote where ADF allows none: its blocks go to the block around it.
    NestedQuote,
    CodeBlock {
        language: Option<String>,
    },
    BulletList,
    OrderedList {
        start: u64,
    },
    ListItem,
    Table,
    TableRow,
    TableCell {
        header: bool,
    },
}

impl BlockKind {
    fn accepts_inline(&self) -> bool {
        matches!(
            self,
            BlockKind::Paragraph
                | BlockKind::ImplicitParagraph
                | BlockKind::Heading { .. }
                | BlockKind::CodeBlock { .. }
                | BlockKind::TableCell { .. }
        )
    }
}

struct Block {
    kind: BlockKind,
    content: Vec<Value>,
}

/// The table being read.
struct TableState {
    /// Rows written as lines of text, where ADF allows no table.
    as_text: bool,
    in_head: bool,
    cells_in_row: usize,
    /// Source offset just past the row's last cell.
    cells_end: usize,
}

struct Visitor<'s> {
    source: &'s str,
    blocks: Vec<Block>,
    marks: Vec<Value>,
    table: Option<TableState>,
    /// Text of the HTML block being read.
    html: String,
    /// Inline nodes written so far.
    inline_count: usize,
    /// `inline_count` when each open link or image began, with its target.
    open_links: Vec<(usize, String)>,
    /// Where each reference definition that a link uses starts.
    used_definitions: HashSet<usize>,
    /// Labels of the reference links seen.
    reference_labels: Vec<String>,
}

impl<'s> Visitor<'s> {
    fn new(source: &'s str) -> Self {
        Self {
            source,
            blocks: vec![Block {
                kind: BlockKind::Doc,
                content: Vec::new(),
            }],
            marks: Vec::new(),
            table: None,
            html: String::new(),
            inline_count: 0,
            open_links: Vec::new(),
            used_definitions: HashSet::new(),
            reference_labels: Vec::new(),
        }
    }

    fn handle(&mut self, event: Event, range: Range<usize>) {
        match event {
            Event::Start(Tag::TableCell) => self.start_cell(range.end),
            Event::End(TagEnd::TableCell) => {}
            Event::End(TagEnd::TableHead | TagEnd::TableRow) => self.end_row(range.end),
            Event::Start(tag) => self.start_tag(tag),
            Event::End(end) => self.end_tag(end),
            Event::Text(text) => self.emit_text(text.as_ref()),
            Event::Code(text) => self.emit_inline_code(text.as_ref()),
            Event::SoftBreak => self.emit_text(" "),
            Event::HardBreak => self.emit_inline(json!({ "type": "hardBreak" })),
            Event::Rule => {
                self.close_implicit_paragraph();
                if self.in_list_item_or_quote() {
                    self.push_block(BlockKind::Paragraph);
                    self.emit_text("---");
                    self.pop_block();
                } else {
                    self.attach_to_current(json!({ "type": "rule" }));
                }
            }
            Event::Html(html) => self.html.push_str(&html),
            Event::InlineHtml(html) => self.emit_lines(&html),
            Event::FootnoteReference(label) => self.emit_text(&format!("[^{label}]")),
            Event::TaskListMarker(done) => {
                self.emit_text(if done { "[x] " } else { "[ ] " });
            }
            Event::InlineMath(math) => self.emit_text(&format!("${math}$")),
            Event::DisplayMath(math) => self.emit_lines(&format!("$${math}$$")),
        }
    }

    /// Whether what is being read is inside a list item or a quote, where ADF
    /// allows no table, heading, divider or further quote.
    fn in_list_item_or_quote(&self) -> bool {
        self.blocks
            .iter()
            .any(|b| matches!(b.kind, BlockKind::ListItem | BlockKind::BlockQuote))
    }

    fn start_table(&mut self) {
        let as_text = self.in_list_item_or_quote();
        if !as_text {
            self.push_block(BlockKind::Table);
        }
        self.table = Some(TableState {
            as_text,
            in_head: false,
            cells_in_row: 0,
            cells_end: 0,
        });
    }

    fn start_row(&mut self, head: bool) {
        let Some(table) = self.table.as_mut() else {
            return;
        };
        table.in_head = head;
        table.cells_in_row = 0;
        let kind = if table.as_text {
            BlockKind::Paragraph
        } else {
            BlockKind::TableRow
        };
        self.push_block(kind);
    }

    /// A cell stays open until the next one starts or its row ends.
    fn start_cell(&mut self, end: usize) {
        let Some(table) = self.table.as_mut() else {
            return;
        };
        let (as_text, header, first) = (table.as_text, table.in_head, table.cells_in_row == 0);
        table.cells_in_row += 1;
        table.cells_end = end;
        if as_text {
            if !first {
                self.emit_text(" | ");
            }
            return;
        }
        if !first {
            self.pop_block();
        }
        self.push_block(BlockKind::TableCell { header });
    }

    fn end_row(&mut self, row_end: usize) {
        let Some(table) = self.table.as_ref() else {
            return;
        };
        let (as_text, has_cell, cells_end) =
            (table.as_text, table.cells_in_row > 0, table.cells_end);
        // The parser discards cells beyond the header's columns: keep their
        // source text at the end of the last cell.
        let source = self.source;
        let rest = source.get(cells_end..row_end).unwrap_or("").trim();
        let rest = rest.strip_prefix('|').unwrap_or(rest);
        let rest = match rest.strip_suffix('|') {
            Some(cut) if !cut.ends_with('\\') => cut,
            _ => rest,
        }
        .trim();
        if has_cell && !rest.is_empty() {
            self.emit_text(&format!(" | {rest}"));
        }
        if has_cell && !as_text {
            self.pop_block();
        }
        self.pop_block();
    }

    /// Text that may span lines, as HTML does.
    fn emit_lines(&mut self, text: &str) {
        for (i, line) in text.trim_end().split('\n').enumerate() {
            if i > 0 {
                self.emit_inline(json!({ "type": "hardBreak" }));
            }
            self.emit_text(line.trim_end_matches('\r'));
        }
    }

    /// A `[label]: target` line that no link uses renders as nothing in
    /// markdown, and its words would be lost: write it out at the end.
    fn keep_unused_definitions(&mut self, definitions: &RefDefs) {
        for label in &self.reference_labels {
            if let Some(definition) = definitions.get(label) {
                self.used_definitions.insert(definition.span.start);
            }
        }
        let mut unused: Vec<Range<usize>> = definitions
            .iter()
            .map(|(_, definition)| definition.span.clone())
            .filter(|span| !self.used_definitions.contains(&span.start))
            .collect();
        unused.extend(repeated_definitions(self.source, definitions));
        unused.sort_by_key(|span| span.start);
        let source = self.source;
        for span in unused {
            self.push_block(BlockKind::Paragraph);
            self.emit_lines(source.get(span).unwrap_or(""));
            self.pop_block();
        }
    }

    fn start_tag(&mut self, tag: Tag) {
        let is_inline = matches!(
            &tag,
            Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. } | Tag::Image { .. }
        );
        if !is_inline {
            self.close_implicit_paragraph();
        }

        match tag {
            Tag::Paragraph => self.push_block(BlockKind::Paragraph),
            // Where ADF allows no heading, its words are a bold paragraph.
            Tag::Heading { .. } if self.in_list_item_or_quote() => {
                self.push_block(BlockKind::Paragraph);
                self.marks.push(json!({ "type": "strong" }));
            }
            Tag::Heading { level, .. } => {
                self.push_block(BlockKind::Heading {
                    level: level as u32,
                });
            }
            Tag::BlockQuote(_) => self.push_block(if self.in_list_item_or_quote() {
                BlockKind::NestedQuote
            } else {
                BlockKind::BlockQuote
            }),
            Tag::CodeBlock(kind) => {
                let language = match kind {
                    CodeBlockKind::Fenced(lang) if !lang.is_empty() => Some(lang.to_string()),
                    CodeBlockKind::Fenced(_) | CodeBlockKind::Indented => None,
                };
                self.push_block(BlockKind::CodeBlock { language });
            }
            Tag::List(start) => self.push_block(match start {
                Some(start) => BlockKind::OrderedList { start },
                None => BlockKind::BulletList,
            }),
            Tag::Item => self.push_block(BlockKind::ListItem),
            Tag::Emphasis => self.marks.push(json!({ "type": "em" })),
            Tag::Strong => self.marks.push(json!({ "type": "strong" })),
            Tag::Strikethrough => self.marks.push(json!({ "type": "strike" })),
            // Images fall back to a hyperlinked alt-text span because ADF
            // `media` nodes require an uploaded media ID we don't have.
            Tag::Link {
                dest_url,
                title,
                id,
                ..
            }
            | Tag::Image {
                dest_url,
                title,
                id,
                ..
            } => {
                if !id.is_empty() {
                    self.reference_labels.push(id.to_string());
                }
                self.open_links
                    .push((self.inline_count, dest_url.to_string()));
                self.push_link_mark(&dest_url, &title);
            }
            Tag::Table(_) => self.start_table(),
            Tag::TableHead => self.start_row(true),
            Tag::TableRow => self.start_row(false),
            Tag::HtmlBlock => self.push_block(BlockKind::Paragraph),
            Tag::FootnoteDefinition(label) => {
                self.push_block(BlockKind::Paragraph);
                self.emit_text(&format!("[^{label}]:"));
                self.pop_block();
            }
            Tag::TableCell
            | Tag::MetadataBlock(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition => {}
        }
    }

    fn push_link_mark(&mut self, href: &str, title: &str) {
        let mut attrs = json!({ "href": href });
        if !title.is_empty() {
            attrs["title"] = json!(title);
        }
        self.marks.push(json!({ "type": "link", "attrs": attrs }));
    }

    fn end_tag(&mut self, end: TagEnd) {
        if matches!(end, TagEnd::Item | TagEnd::BlockQuote(_) | TagEnd::List(_)) {
            self.close_implicit_paragraph();
        }

        match end {
            TagEnd::Heading(_) => {
                if self.in_list_item_or_quote() {
                    self.pop_mark("strong");
                }
                self.pop_block();
            }
            TagEnd::Paragraph
            | TagEnd::BlockQuote(_)
            | TagEnd::CodeBlock
            | TagEnd::List(_)
            | TagEnd::Item => self.pop_block(),
            TagEnd::Emphasis => self.pop_mark("em"),
            TagEnd::Strong => self.pop_mark("strong"),
            TagEnd::Strikethrough => self.pop_mark("strike"),
            TagEnd::Link | TagEnd::Image => {
                // With no label the target is all there is to show.
                if let Some((before, href)) = self.open_links.pop() {
                    if before == self.inline_count {
                        self.emit_text(&href);
                    }
                }
                self.pop_mark("link");
            }
            TagEnd::Table => {
                if self.table.take().is_some_and(|table| !table.as_text) {
                    self.pop_block();
                }
            }
            TagEnd::HtmlBlock => {
                let html = std::mem::take(&mut self.html);
                self.emit_lines(&html);
                self.pop_block();
            }
            TagEnd::TableHead
            | TagEnd::TableRow
            | TagEnd::TableCell
            | TagEnd::FootnoteDefinition
            | TagEnd::MetadataBlock(_)
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition => {}
        }
    }

    fn emit_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.ensure_inline_container();
        // Code blocks hold plain text with no marks — ADF doesn't allow them there.
        let in_code_block = matches!(self.current_kind(), BlockKind::CodeBlock { .. });
        let marks = dedup_marks(&self.marks);
        let node = if in_code_block || marks.is_empty() {
            json!({ "type": "text", "text": text })
        } else {
            json!({ "type": "text", "text": text, "marks": marks })
        };
        self.attach_inline(node);
    }

    fn attach_inline(&mut self, node: Value) {
        self.inline_count += 1;
        self.attach_to_current(node);
    }

    fn emit_inline_code(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.ensure_inline_container();
        // ADF permits `code` to combine only with `link` — any other active
        // mark (em/strong/strike) on a code span makes Jira reject the whole
        // document, so the illegal ones are dropped for the span alone.
        let links: Vec<Value> = self
            .marks
            .iter()
            .filter(|m| m["type"] == "link")
            .cloned()
            .collect();
        let mut marks = dedup_marks(&links);
        marks.push(json!({ "type": "code" }));
        self.attach_inline(json!({
            "type": "text",
            "text": text,
            "marks": marks
        }));
    }

    fn emit_inline(&mut self, node: Value) {
        self.ensure_inline_container();
        self.attach_inline(node);
    }

    fn ensure_inline_container(&mut self) {
        if !self.current_kind().accepts_inline() {
            self.push_block(BlockKind::ImplicitParagraph);
        }
    }

    fn close_implicit_paragraph(&mut self) {
        if matches!(self.current_kind(), BlockKind::ImplicitParagraph) {
            self.pop_block();
        }
    }

    fn current_kind(&self) -> &BlockKind {
        &self.blocks.last().expect("block stack never empty").kind
    }

    fn push_block(&mut self, kind: BlockKind) {
        self.blocks.push(Block {
            kind,
            content: Vec::new(),
        });
    }

    fn pop_block(&mut self) {
        if self.blocks.len() <= 1 {
            warn!("markdown_to_adf: attempted to pop the root doc — parser state corrupt");
            return;
        }
        let block = self.blocks.pop().expect("length > 1 checked above");
        if block.kind == BlockKind::NestedQuote {
            for node in block.content {
                self.attach_to_current(node);
            }
            return;
        }
        let node = block_to_value(block);
        self.attach_to_current(node);
    }

    fn attach_to_current(&mut self, node: Value) {
        if let Some(top) = self.blocks.last_mut() {
            top.content.push(node);
        }
    }

    fn pop_mark(&mut self, ty: &str) {
        if let Some(pos) = self.marks.iter().rposition(|m| m["type"] == ty) {
            self.marks.remove(pos);
        }
    }

    fn finish(mut self) -> Value {
        let original = self.source;
        while self.blocks.len() > 1 {
            self.pop_block();
        }
        let Some(doc) = self.blocks.pop() else {
            return fallback_doc(original);
        };
        if !matches!(doc.kind, BlockKind::Doc) {
            warn!("markdown_to_adf: root stack frame is not Doc after drain");
            return fallback_doc(original);
        }
        block_to_value(doc)
    }
}

/// ADF wants at least one block in a list item or a quote.
fn or_empty_paragraph(content: Vec<Value>) -> Vec<Value> {
    if content.is_empty() {
        vec![json!({ "type": "paragraph", "content": [] })]
    } else {
        content
    }
}

fn block_to_value(block: Block) -> Value {
    match block.kind {
        BlockKind::Doc => json!({
            "type": "doc",
            "version": 1,
            "content": block.content,
        }),
        BlockKind::Paragraph | BlockKind::ImplicitParagraph => json!({
            "type": "paragraph",
            "content": block.content,
        }),
        BlockKind::Heading { level } => json!({
            "type": "heading",
            "attrs": { "level": level },
            "content": block.content,
        }),
        BlockKind::BlockQuote => json!({
            "type": "blockquote",
            "content": or_empty_paragraph(block.content),
        }),
        // Unwrapped by `pop_block`, so never reached.
        BlockKind::NestedQuote => json!({
            "type": "blockquote",
            "content": block.content,
        }),
        BlockKind::CodeBlock { language } => match language {
            Some(lang) => json!({
                "type": "codeBlock",
                "attrs": { "language": lang },
                "content": block.content,
            }),
            None => json!({
                "type": "codeBlock",
                "content": block.content,
            }),
        },
        BlockKind::BulletList => json!({
            "type": "bulletList",
            "content": block.content,
        }),
        // A list that starts elsewhere keeps its number: "2024." is a word.
        BlockKind::OrderedList { start: 1 } => json!({
            "type": "orderedList",
            "content": block.content,
        }),
        BlockKind::OrderedList { start } => json!({
            "type": "orderedList",
            "attrs": { "order": start },
            "content": block.content,
        }),
        BlockKind::ListItem => json!({
            "type": "listItem",
            "content": or_empty_paragraph(block.content),
        }),
        BlockKind::Table => json!({
            "type": "table",
            "content": block.content,
        }),
        BlockKind::TableRow => json!({
            "type": "tableRow",
            "content": block.content,
        }),
        BlockKind::TableCell { header } => json!({
            "type": if header { "tableHeader" } else { "tableCell" },
            "content": [{ "type": "paragraph", "content": block.content }],
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark_types(text_node: &Value) -> Vec<&str> {
        text_node["marks"]
            .as_array()
            .map(|arr| arr.iter().filter_map(|m| m["type"].as_str()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn duplicate_marks_of_one_type_are_deduped() {
        // Nested same-type emphasis (`*_x_*`) must not stack two `em` marks.
        let v = markdown_to_adf("*_x_*");
        assert_eq!(mark_types(&v["content"][0]["content"][0]), vec!["em"]);
    }

    #[test]
    fn inline_code_keeps_only_legal_marks() {
        // ADF: `code` may combine only with `link` — em/strong/strike on a
        // code span must be dropped for the span alone.
        let v = markdown_to_adf("_Fingerprint: `errfp-bac1b67f1013` tail_");
        let para = &v["content"][0]["content"];
        assert_eq!(mark_types(&para[0]), vec!["em"], "leading italic text");
        assert_eq!(mark_types(&para[1]), vec!["code"], "code span sheds em");
        assert_eq!(para[1]["text"], "errfp-bac1b67f1013");
        assert_eq!(mark_types(&para[2]), vec!["em"], "trailing italic text");

        let v = markdown_to_adf("**~~`x`~~**");
        let code = &v["content"][0]["content"][0];
        assert_eq!(mark_types(code), vec!["code"]);
    }

    #[test]
    fn inline_code_inside_a_link_keeps_the_link_mark() {
        let v = markdown_to_adf("[`docs`](https://example.com)");
        let code = &v["content"][0]["content"][0];
        let marks = mark_types(code);
        assert_eq!(marks, vec!["link", "code"]);
    }

    #[test]
    fn empty_string_produces_empty_doc() {
        let v = markdown_to_adf("");
        assert_eq!(v, json!({ "type": "doc", "version": 1, "content": [] }));
    }

    #[test]
    fn whitespace_only_produces_empty_doc() {
        let v = markdown_to_adf("   \n\n   ");
        assert_eq!(v["content"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn plain_paragraph_has_no_marks_field() {
        let v = markdown_to_adf("hello world");
        let text = &v["content"][0]["content"][0];
        assert_eq!(v["type"], "doc");
        assert_eq!(v["version"], 1);
        assert_eq!(v["content"][0]["type"], "paragraph");
        assert_eq!(text["type"], "text");
        assert_eq!(text["text"], "hello world");
        // ADF validators reject empty marks arrays — ensure we omit the field.
        assert!(text.get("marks").is_none());
    }

    #[test]
    fn heading_levels_h1_through_h6() {
        for (md, level) in [
            ("# h1", 1),
            ("## h2", 2),
            ("### h3", 3),
            ("#### h4", 4),
            ("##### h5", 5),
            ("###### h6", 6),
        ] {
            let v = markdown_to_adf(md);
            assert_eq!(v["content"][0]["type"], "heading", "md: {md}");
            assert_eq!(v["content"][0]["attrs"]["level"], level, "md: {md}");
        }
    }

    #[test]
    fn bold_mark() {
        let v = markdown_to_adf("**bold**");
        let text = &v["content"][0]["content"][0];
        assert_eq!(text["text"], "bold");
        assert_eq!(mark_types(text), vec!["strong"]);
    }

    #[test]
    fn italic_mark() {
        let v = markdown_to_adf("_italic_");
        let text = &v["content"][0]["content"][0];
        assert_eq!(text["text"], "italic");
        assert_eq!(mark_types(text), vec!["em"]);
    }

    #[test]
    fn bold_italic_combined() {
        let v = markdown_to_adf("***both***");
        let text = &v["content"][0]["content"][0];
        assert_eq!(text["text"], "both");
        let marks = mark_types(text);
        assert!(marks.contains(&"strong"), "marks: {:?}", marks);
        assert!(marks.contains(&"em"), "marks: {:?}", marks);
    }

    #[test]
    fn inline_code_mark() {
        let v = markdown_to_adf("`foo`");
        let text = &v["content"][0]["content"][0];
        assert_eq!(text["text"], "foo");
        assert_eq!(mark_types(text), vec!["code"]);
    }

    #[test]
    fn strikethrough_mark() {
        let v = markdown_to_adf("~~gone~~");
        let text = &v["content"][0]["content"][0];
        assert_eq!(text["text"], "gone");
        assert_eq!(mark_types(text), vec!["strike"]);
    }

    #[test]
    fn link_mark() {
        let v = markdown_to_adf("[label](https://example.com)");
        let text = &v["content"][0]["content"][0];
        assert_eq!(text["text"], "label");
        assert_eq!(text["marks"][0]["type"], "link");
        assert_eq!(text["marks"][0]["attrs"]["href"], "https://example.com");
    }

    #[test]
    fn link_containing_inline_code_has_both_marks() {
        let v = markdown_to_adf("[`foo`](https://x)");
        let text = &v["content"][0]["content"][0];
        assert_eq!(text["text"], "foo");
        let marks = mark_types(text);
        assert!(marks.contains(&"code"), "marks: {:?}", marks);
        assert!(marks.contains(&"link"), "marks: {:?}", marks);
    }

    #[test]
    fn fenced_code_with_language() {
        let v = markdown_to_adf("```rust\nfn main() {}\n```");
        let block = &v["content"][0];
        assert_eq!(block["type"], "codeBlock");
        assert_eq!(block["attrs"]["language"], "rust");
        assert_eq!(block["content"][0]["type"], "text");
        assert!(block["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("fn main()"));
        // No marks allowed inside codeBlock.
        assert!(block["content"][0].get("marks").is_none());
    }

    #[test]
    fn fenced_code_without_language_has_no_language_attr() {
        let v = markdown_to_adf("```\nplain\n```");
        let block = &v["content"][0];
        assert_eq!(block["type"], "codeBlock");
        let has_lang = block.get("attrs").and_then(|a| a.get("language")).is_some();
        assert!(!has_lang, "block: {block}");
    }

    #[test]
    fn bullet_list_items_wrap_text_in_paragraphs() {
        let v = markdown_to_adf("- one\n- two");
        let list = &v["content"][0];
        assert_eq!(list["type"], "bulletList");
        let items = list["content"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["type"], "listItem");
        // Tight-list items auto-wrap in paragraph for ADF validity.
        assert_eq!(items[0]["content"][0]["type"], "paragraph");
        assert_eq!(items[0]["content"][0]["content"][0]["text"], "one");
        assert_eq!(items[1]["content"][0]["content"][0]["text"], "two");
    }

    #[test]
    fn ordered_list() {
        let v = markdown_to_adf("1. first\n2. second");
        let list = &v["content"][0];
        assert_eq!(list["type"], "orderedList");
        assert_eq!(list["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn nested_list() {
        let v = markdown_to_adf("- outer\n  - inner");
        let outer = &v["content"][0];
        assert_eq!(outer["type"], "bulletList");
        let outer_item = &outer["content"][0];
        // Outer item: paragraph + nested bulletList
        let inner_list = outer_item["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["type"] == "bulletList")
            .expect("nested bulletList");
        assert_eq!(
            inner_list["content"][0]["content"][0]["content"][0]["text"],
            "inner"
        );
    }

    #[test]
    fn blockquote_with_two_paragraphs() {
        let v = markdown_to_adf("> quoted\n>\n> twice");
        let bq = &v["content"][0];
        assert_eq!(bq["type"], "blockquote");
        let paras = bq["content"].as_array().unwrap();
        assert_eq!(paras.len(), 2);
        assert_eq!(paras[0]["type"], "paragraph");
    }

    #[test]
    fn hard_break_emits_hardbreak_node() {
        let v = markdown_to_adf("line one  \nline two");
        let p = &v["content"][0];
        let types: Vec<&str> = p["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["type"].as_str().unwrap())
            .collect();
        assert!(types.contains(&"hardBreak"), "types: {:?}", types);
    }

    #[test]
    fn soft_break_joins_with_space() {
        let v = markdown_to_adf("line one\nline two");
        let p = &v["content"][0];
        let joined: String = p["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["text"].as_str())
            .collect();
        assert!(joined.contains("line one line two"), "joined: {joined:?}");
    }

    /// The text a reader sees: a space between blocks, none within one.
    fn visible(node: &Value) -> String {
        if let Some(text) = node["text"].as_str() {
            return text.to_string();
        }
        if node["type"] == "hardBreak" {
            return " ".to_string();
        }
        let children = node["content"].as_array().cloned().unwrap_or_default();
        let inline = matches!(node["type"].as_str(), Some("paragraph" | "heading"));
        children
            .iter()
            .map(visible)
            .collect::<Vec<_>>()
            .join(if inline { "" } else { " " })
    }

    /// The ADF rules this converter could break with a table or added text.
    fn assert_valid(node: &Value, parent: &str) {
        let ty = node["type"].as_str().expect("every node has a type");
        let children = node["content"].as_array().cloned().unwrap_or_default();
        match ty {
            "text" => assert!(!node["text"].as_str().unwrap().is_empty()),
            "table" => {
                assert_eq!(parent, "doc", "ADF allows a table here only at the top");
                assert!(!children.is_empty());
            }
            "tableRow" => assert_eq!(parent, "table"),
            "tableHeader" | "tableCell" => {
                assert_eq!(parent, "tableRow");
                assert!(!children.is_empty(), "a cell needs a paragraph");
                assert!(children.iter().all(|c| c["type"] == "paragraph"));
            }
            "listItem" | "blockquote" => {
                assert!(!children.is_empty());
                // What both may hold, of the blocks this converter writes.
                for child in &children {
                    let kind = child["type"].as_str().unwrap();
                    assert!(
                        ["paragraph", "bulletList", "orderedList", "codeBlock"].contains(&kind),
                        "ADF allows no {kind} in a {ty}"
                    );
                }
            }
            _ => {}
        }
        for child in &children {
            assert_valid(child, ty);
        }
    }

    #[test]
    fn table_renders_as_an_adf_table_with_marks() {
        let v = markdown_to_adf(
            "| Name | Notes |\n|---|---|\n| **bold** | `code` |\n| [link](https://x) | two |",
        );
        assert_valid(&v, "");
        let table = &v["content"][0];
        assert_eq!(table["type"], "table");
        let rows = table["content"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        let cell = |r: usize, c: usize| &rows[r]["content"][c];
        let text = |r: usize, c: usize| &cell(r, c)["content"][0]["content"][0];
        assert_eq!(cell(0, 0)["type"], "tableHeader");
        assert_eq!(cell(1, 0)["type"], "tableCell");
        assert_eq!(text(0, 1)["text"], "Notes");
        assert_eq!(mark_types(text(1, 0)), vec!["strong"]);
        assert_eq!(mark_types(text(1, 1)), vec!["code"]);
        assert_eq!(mark_types(text(2, 0)), vec!["link"]);
        assert_eq!(text(2, 0)["marks"][0]["attrs"]["href"], "https://x");
    }

    #[test]
    fn empty_cells_and_short_rows_hold_an_empty_paragraph() {
        let v = markdown_to_adf("| a | b | c |\n|---|---|---|\n|  | 2 |  |\n| 1 |");
        assert_valid(&v, "");
        let rows = v["content"][0]["content"].as_array().unwrap();
        for row in &rows[1..] {
            assert_eq!(row["content"].as_array().unwrap().len(), 3);
        }
        assert_eq!(
            rows[2]["content"][2],
            json!({ "type": "tableCell", "content": [{ "type": "paragraph", "content": [] }] })
        );
    }

    #[test]
    fn cells_beyond_the_header_keep_their_words() {
        let v = markdown_to_adf("| a |\n|---|\n| one | two | three |\n| `x|y` |");
        assert_valid(&v, "");
        let text = visible(&v);
        for word in ["one", "two", "three", "x", "y"] {
            assert!(text.contains(word), "lost {word}: {text}");
        }
    }

    #[test]
    fn table_in_a_list_item_or_quote_becomes_rows_of_text() {
        for md in [
            "- item\n\n  | a | b |\n  |---|---|\n  | **one** | two |",
            "> | a | b |\n> |---|---|\n> | **one** | two |",
        ] {
            let v = markdown_to_adf(md);
            assert_valid(&v, "");
            let text = visible(&v);
            assert!(text.contains("a | b"), "md: {md}, got: {text}");
            assert!(text.contains("one | two"), "md: {md}, got: {text}");
            assert!(v.to_string().contains("strong"), "md: {md}");
        }
    }

    /// The text nodes of a document, in order.
    fn text_nodes(node: &Value) -> Vec<&Value> {
        if node["type"] == "text" {
            return vec![node];
        }
        node["content"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(text_nodes)
            .collect()
    }

    #[test]
    fn heading_in_a_list_item_or_quote_becomes_a_bold_paragraph() {
        for md in [
            "- # Title **here** `code` [link](https://x)\n\n  after",
            "> # Title **here** `code` [link](https://x)\n>\n> after",
            "> - # Title **here** `code` [link](https://x)\n>\n>   after",
        ] {
            let v = markdown_to_adf(md);
            assert_valid(&v, "");
            assert_eq!(visible(&v), "Title here code link after", "md: {md}");
            for node in text_nodes(&v) {
                let marks = mark_types(node);
                match node["text"].as_str().unwrap() {
                    "after" => assert!(marks.is_empty(), "md: {md}"),
                    // ADF lets code combine with a link only.
                    "code" => assert_eq!(marks, vec!["code"], "md: {md}"),
                    "link" => assert_eq!(marks, vec!["strong", "link"], "md: {md}"),
                    _ => assert_eq!(marks, vec!["strong"], "md: {md}"),
                }
            }
        }
    }

    #[test]
    fn divider_in_a_list_item_or_quote_becomes_a_line_of_text() {
        for md in [
            "- before\n\n  ---\n\n  after",
            "> before\n>\n> ---\n>\n> after",
        ] {
            let v = markdown_to_adf(md);
            assert_valid(&v, "");
            assert_eq!(visible(&v), "before --- after", "md: {md}");
        }
    }

    #[test]
    fn quote_in_a_list_item_or_quote_gives_its_blocks_to_it() {
        for md in [
            "- before\n\n  > quoted **words**\n\n  after",
            "> before\n>\n> > quoted **words**\n>\n> after",
        ] {
            let v = markdown_to_adf(md);
            assert_valid(&v, "");
            assert_eq!(visible(&v), "before quoted words after", "md: {md}");
            assert!(v.to_string().contains("strong"), "md: {md}");
        }
    }

    #[test]
    fn an_empty_list_item_or_quote_holds_an_empty_paragraph() {
        for md in ["-", ">", "- >"] {
            assert_valid(&markdown_to_adf(md), "");
        }
    }

    #[test]
    fn code_block_in_a_list_item_or_quote_stays_a_code_block() {
        for md in ["- item\n\n  ```\n  let x;\n  ```", "> ```\n> let x;\n> ```"] {
            let v = markdown_to_adf(md);
            assert_valid(&v, "");
            assert!(v.to_string().contains("codeBlock"), "md: {md}");
        }
    }

    #[test]
    fn text_around_a_table_stays_in_order() {
        let v = markdown_to_adf("before\n\n| a |\n|---|\n| 1 |\n\nafter");
        let types: Vec<&str> = v["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, vec!["paragraph", "table", "paragraph"]);
        assert_eq!(visible(&v), "before a 1 after");
    }

    #[test]
    fn every_word_that_goes_in_comes_out() {
        for md in [
            "| head | other |\n|---|---|\n| cell | value | extra |",
            "- | head |\n  |---|\n  | cell |",
            "text <span>inline</span> more",
            "<div>\nblock words\n</div>\n\nafter",
            "- <!-- hidden remark -->",
            "a Vec<String> outside code",
            "cost $alpha$ and\n\n$$\nbeta\n$$",
            "claim[^note]\n\n[^note]: the footnote words",
            "> quoted[^q]\n>\n> [^q]: quoted footnote",
            "- [ ] open task\n- [x] closed task",
            "[Note]: remember",
            "[Status]: done\n[Status]: verified\n[status]: shipped",
            "[see][a]\n\n[a]: https://one.example\n[a]: https://two.example",
            "[x]: a\n\n> |h|\n> |-|\n[x]: lost",
            "see [this][ref]\n\n[ref]: https://example.com \"titled words\"",
            "[](https://example.com/empty) and ![](https://example.com/image.png)",
        ] {
            let v = markdown_to_adf(md);
            assert_valid(&v, "");
            // The whole document: link targets and titles count as kept.
            let out = format!("{} {v}", visible(&v));
            for word in md.split(|c: char| !c.is_alphabetic()) {
                assert!(out.contains(word), "lost {word:?} from {md:?}: {out}");
            }
            assert!(!out.contains("unsupported: table"), "md: {md}");
        }
    }

    #[test]
    fn ordered_list_keeps_its_start_number() {
        let v = markdown_to_adf("2024. Revenue fell");
        assert_eq!(v["content"][0]["attrs"]["order"], 2024);
        let v = markdown_to_adf("1. first");
        assert!(v["content"][0].get("attrs").is_none());
    }

    #[test]
    fn task_markers_and_footnotes_show_as_written() {
        let text = visible(&markdown_to_adf("- [ ] open\n- [x] shut"));
        assert_eq!(text, "[ ] open [x] shut");
        let text = visible(&markdown_to_adf("claim[^1]\n\n[^1]: source"));
        assert_eq!(text, "claim[^1] [^1]: source");
    }

    #[test]
    fn image_renders_as_link_with_alt_text() {
        let v = markdown_to_adf("![alt](https://img/example.png)");
        let text = &v["content"][0]["content"][0];
        assert_eq!(text["text"], "alt");
        assert_eq!(text["marks"][0]["type"], "link");
        assert_eq!(text["marks"][0]["attrs"]["href"], "https://img/example.png");
    }

    #[test]
    fn mixed_document_with_heading_paragraph_list_and_code() {
        let md = "\
# Summary

This is a **bold** update.

- first item
- second `code` item

```rust
fn main() {}
```
";
        let v = markdown_to_adf(md);
        let blocks: Vec<&str> = v["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            blocks,
            vec!["heading", "paragraph", "bulletList", "codeBlock"]
        );
    }
}
