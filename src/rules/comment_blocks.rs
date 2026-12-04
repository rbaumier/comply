//! Logical comment blocks — the unit the prose rules measure.
//!
//! Tree-sitter and oxc both emit one node per `//` line.
//! A sentence wrapped over two lines is invisible to a per-node check.
//! Prose rules therefore ask for blocks, not nodes.

/// One comment token as reported by a backend.
/// `line` and `column` are 1-based; `start_byte` orders tokens in source order.
pub struct RawComment {
    pub start_byte: usize,
    pub line: usize,
    pub column: usize,
    pub raw: String,
    pub is_line: bool,
}

/// What one physical comment line carries.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LineKind {
    /// Written text — the only kind that reads as sentences.
    Prose,
    /// A sample the author transcribed.
    /// Fenced lines and `@example` bodies hold one.
    Code,
    /// A fence, a heading, a directive or a bare tag.
    /// It frames the prose around it and belongs to no sentence.
    Structure,
    /// A line framed by a drawn rule, as in `─── Section ───`.
    /// It divides the comments around it and belongs to no sentence.
    Banner,
}

/// One marker-stripped physical line, with the row it sits on and what it holds.
pub struct BlockLine {
    pub line: usize,
    pub text: String,
    pub kind: LineKind,
}

/// The comment a reader sees as one unit, anchored on its first line.
/// Every line of the run is kept, each tagged with the `LineKind` it carries.
pub struct CommentBlock {
    pub line: usize,
    pub column: usize,
    pub lines: Vec<BlockLine>,
    /// Whether the block opens its file.
    pub is_file_head: bool,
}

impl CommentBlock {
    /// Every non-empty line joined by a space, as one string.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for line in self.lines.iter().filter(|l| !l.text.is_empty()) {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&line.text);
        }
        out
    }

    /// How many words of prose the block spends.
    ///
    /// A transcribed sample, a banner and a tool directive cost nothing: their
    /// length is fixed by what they show, not by how much the author had to
    /// explain, and half of one shows nothing.
    pub fn word_count(&self) -> usize {
        self.lines
            .iter()
            .filter(|line| line.kind == LineKind::Prose)
            .map(|line| line.text.split_whitespace().filter(|t| is_word(t)).count())
            .sum()
    }

    /// True when the block spends more than `max` words on saying something.
    ///
    /// The word budget of `comment-max-block-words`, read as a property of the
    /// block so that every rule asking "has this comment explained itself?"
    /// reads the same number off the same measurement.
    pub fn exceeds_budget(&self, max: usize) -> bool {
        self.word_count() > max && !self.is_license()
    }

    /// True for the license header opening a file.
    /// The license fixes its wording and its length.
    /// A marker leads its text, or SPDX names it.
    pub fn is_license(&self) -> bool {
        const MARKERS: &[&str] = &[
            "copyright",
            SPDX,
            "licensed under",
            "licensed to the",
            "all rights reserved",
            "@license",
            "@copyright",
        ];
        let mut written = self.lines.iter();
        let opening = written.find(|line| line.text.split_whitespace().any(is_word));
        let opening = opening.map_or_else(String::new, |line| line.text.to_lowercase());
        let is_marked = MARKERS.iter().any(|marker| opening.contains(marker));
        let has_spdx = self.text().to_lowercase().contains(SPDX);
        self.is_file_head && (is_marked || has_spdx)
    }
}

/// The tag naming a license by its SPDX identifier.
const SPDX: &str = "spdx-license-identifier";

/// Every end a language may give a row.
const ROW_ENDS: [char; 4] = crate::rules::file_size_limit::ROW_ENDS;

/// The row ends git reads as no line end.
const LONE_ENDS: [char; 3] = ['\r', '\u{2028}', '\u{2029}'];

/// True when `token` reads as a word of prose.
///
/// A run of punctuation carries no prose: `«`, `»`, `—` and `───` are what
/// surrounds words, not words. Neither is markup or code, which a written word
/// never spells with an angle bracket, a brace or an equals sign — `<div`,
/// `class="palette"` and `div{width:2rem}` are transcribed syntax. Nor is a
/// number: the letters in `0x00010000` and `1024u32` spell a radix and a type,
/// not a word.
pub fn is_word(token: &str) -> bool {
    token.chars().any(char::is_alphabetic)
        && !token.contains(['<', '>', '{', '}', '='])
        && !is_numeric_literal(token)
}

/// True when `token` spells one numeric value.
///
/// A digit opens the literal, and its radix prefix, digit separators and type
/// suffix all belong to it. Sentence punctuation may close it, so `0x0001,`
/// and `1024u32.` are still numbers, while a hyphen keeps `64-bit` a word.
fn is_numeric_literal(token: &str) -> bool {
    let value = token.trim_end_matches(['.', ',', ';', ':', ')', ']']);
    value.starts_with(|c: char| c.is_ascii_digit())
        && value.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// True for a documentation comment (`///`, `//!`, `/**`, `/*!`).
/// It states a public symbol's contract, not an inline note.
pub fn is_doc_comment(raw: &str) -> bool {
    let raw = raw.trim_start();
    ["///", "//!", "/**", "/*!"]
        .iter()
        .any(|marker| raw.starts_with(marker))
}

/// Comment openings that address a tool rather than a reader.
/// An external contract fixes their wording, so they are not prose.
/// Matched at the start of a body, so a mid-sentence mention stays prose.
const TOOL_DIRECTIVES: &[&str] = &[
    "eslint ",
    "eslint-disable",
    "eslint-enable",
    "eslint-env",
    "oxlint-disable",
    "oxlint-enable",
    "biome-ignore",
    "prettier-ignore",
    "stylelint-disable",
    "stylelint-enable",
    "tslint:",
    "comply-ignore",
    "@ts-",
    "c8 ignore",
    "v8 ignore",
    "istanbul ignore",
    "@vitest-environment",
    "cspell",
    "deno-lint-ignore",
    "deno-fmt-ignore",
    "@vite-ignore",
    "webpackchunkname",
    "webpackignore",
    "@__pure__",
    "#__pure__",
    "#region",
    "#endregion",
];

/// True when a marker-stripped comment `body` opens with a tool directive.
pub fn is_tool_directive(body: &str) -> bool {
    let head = body.trim_start().to_ascii_lowercase();
    TOOL_DIRECTIVES
        .iter()
        .any(|directive| head.starts_with(directive))
}

/// The tag whose payload JSDoc defines as code.
const EXAMPLE_TAG: &str = "example";

/// A JSDoc block tag opening a doc comment section.
pub struct JsdocTag<'a> {
    /// The tag name, without its `@`.
    pub name: &'a str,
    /// What follows the name, empty when the tag stands alone.
    pub payload: &'a str,
}

/// The block tag a `text` line opens.
///
/// A tag names the section it introduces.
/// It says nothing and belongs to no sentence.
/// Matched by shape: the vocabulary is open.
pub fn jsdoc_block_tag(text: &str) -> Option<JsdocTag<'_>> {
    let rest = text.strip_prefix('@')?;
    let name_len = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    let (name, payload) = rest.split_at(name_len);
    (!name.is_empty()).then(|| JsdocTag {
        name,
        payload: payload.trim(),
    })
}

/// Read one tree-sitter comment node.
/// Returns `None` when the node text is not valid UTF-8.
pub fn from_tree_sitter(node: &tree_sitter::Node, source: &str) -> Option<RawComment> {
    let raw = node.utf8_text(source.as_bytes()).ok()?;
    let position = node.start_position();
    Some(RawComment {
        start_byte: node.start_byte(),
        line: position.row + 1,
        column: position.column + 1,
        raw: raw.to_string(),
        is_line: node.kind() == "line_comment",
    })
}

/// Read every comment oxc parsed out of `source`.
pub fn from_oxc(semantic: &oxc_semantic::Semantic<'_>, source: &str) -> Vec<RawComment> {
    let mut comments = Vec::new();
    for comment in semantic.comments() {
        let start = comment.span.start as usize;
        let Some(raw) = source.get(start..comment.span.end as usize) else {
            continue;
        };
        let (line, column) = crate::oxc_helpers::byte_offset_to_line_col(source, start);
        comments.push(RawComment {
            start_byte: start,
            line,
            column,
            raw: raw.to_string(),
            is_line: raw.trim_start().starts_with("//"),
        });
    }
    comments
}

/// Read the comment lines of a file comply parses as text, such as SQL.
/// Only a comment owning its line is collected.
/// A `--` sitting after code, or inside a string, never opens one.
pub fn from_line_oriented_text(source: &str) -> Vec<RawComment> {
    let mut comments = Vec::new();
    let mut open_block = None;
    let mut byte = 0_usize;
    for (offset, piece) in source.split_inclusive('\n').enumerate() {
        let line = piece.trim_end_matches(['\n', '\r']);
        let mut separator = "\n";
        let mut start = byte;
        for row in rows_in(line) {
            let text = row.trim_end_matches(LONE_ENDS);
            open_block = match open_block {
                Some(block) => extend_block(block, separator, text, &mut comments),
                None => open_comment(text, offset.saturating_add(1), start, &mut comments),
            };
            separator = row.get(text.len()..).unwrap_or_default();
            start = start.saturating_add(row.len());
        }
        byte = byte.saturating_add(piece.len());
    }
    if let Some(unterminated) = open_block {
        comments.push(unterminated);
    }
    comments
}

/// Feed `line` to an open `/* */` block.
/// The block is returned while it stays open, and pushed once it closes.
fn extend_block(
    mut block: RawComment,
    separator: &str,
    line: &str,
    comments: &mut Vec<RawComment>,
) -> Option<RawComment> {
    block.raw.push_str(separator);
    block.raw.push_str(line);
    if !line.contains("*/") {
        return Some(block);
    }
    comments.push(block);
    None
}

/// Open the comment `line` starts, if any.
/// A `/* */` left open is returned so the next line can extend it.
fn open_comment(
    line: &str,
    row: usize,
    byte: usize,
    comments: &mut Vec<RawComment>,
) -> Option<RawComment> {
    let trimmed = line.trim_start();
    let column = line.len() - trimmed.len() + 1;
    let opened = |is_line| RawComment {
        start_byte: byte + column - 1,
        line: row,
        column,
        raw: trimmed.to_string(),
        is_line,
    };
    if trimmed.starts_with("--") {
        comments.push(opened(true));
        return None;
    }
    if !trimmed.starts_with("/*") {
        return None;
    }
    if trimmed.contains("*/") {
        comments.push(opened(false));
        return None;
    }
    Some(opened(false))
}

/// Merge `comments` into the blocks a reader perceives.
/// Line comments merge while the indent and marker continue, blank rows included.
/// A `/* */` node becomes one block on its own.
pub fn merge(mut comments: Vec<RawComment>, source: &str) -> Vec<CommentBlock> {
    comments.sort_by_key(|comment| comment.start_byte);
    comments
        .chunk_by(|previous, next| continues_block(previous, next, source))
        .map(|run| build_block(run, source))
        .collect()
}

/// True when only blank rows precede `start_byte`.
/// Its first row may open with `#!` or `<?`.
fn opens_file(source: &str, start_byte: usize) -> bool {
    let Some(before) = source.get(..start_byte) else {
        return false;
    };
    let mut preceding = before.trim_start_matches('\u{feff}').lines();
    let is_prologue = |row: &str| row.starts_with("#!") || row.starts_with("<?");
    let is_blank = |row: &str| row.trim().is_empty();
    let is_first_row_clear = preceding
        .next()
        .is_none_or(|row| is_blank(row) || is_prologue(row));
    is_first_row_clear && preceding.all(is_blank)
}

/// True when `next` continues the comment `previous` opened.
///
/// Blank rows keep the block open. A paragraph break is a pause inside one
/// comment, not a second comment, and ending the block there would hand each
/// half its own word budget.
///
/// A trailing comment never joins a run, in either direction. It labels the
/// code on its own line and ends with it, so a column of aligned labels is as
/// many blocks as it has lines — not one paragraph with their texts glued
/// together.
fn continues_block(previous: &RawComment, next: &RawComment, source: &str) -> bool {
    previous.is_line
        && next.is_line
        && marker(&next.raw) == marker(&previous.raw)
        && is_aligned_below(previous, next, source)
        && !is_trailing(source, previous.start_byte)
        && !is_trailing(source, next.start_byte)
}

/// Whether `next` sits below `previous`, at its indent.
/// Only blank space parts them.
fn is_aligned_below(previous: &RawComment, next: &RawComment, source: &str) -> bool {
    let end = previous.start_byte.saturating_add(previous.raw.len());
    let span = source.get(previous.start_byte..next.start_byte);
    let gap = source.get(end..next.start_byte);
    let is_below = span.is_some_and(|text| text.contains(ROW_ENDS));
    let is_blank = gap.is_some_and(|text| text.trim().is_empty());
    let is_aligned = indent(source, previous.start_byte) == indent(source, next.start_byte);
    is_below && is_blank && is_aligned
}

/// How many bytes precede `start_byte` on its row.
fn indent(source: &str, start_byte: usize) -> Option<usize> {
    row_before(source, start_byte).map(str::len)
}

/// The text before `start_byte` on its row.
/// Any end a language reads ends the row.
fn row_before(source: &str, start_byte: usize) -> Option<&str> {
    source.get(..start_byte)?.rsplit(ROW_ENDS).next()
}

/// `line` split at each lone CR, LS or PS.
/// An empty line is one empty row.
fn rows_in(line: &str) -> Vec<&str> {
    if line.is_empty() {
        return vec![line];
    }
    line.split_inclusive(LONE_ENDS).collect()
}

/// True when something other than whitespace precedes `start_byte` on its row.
/// That is the structural mark of a comment written to label one line of code:
/// it belongs to what precedes it, so it documents neither the row below it nor
/// anything that follows it.
pub fn is_trailing(source: &str, start_byte: usize) -> bool {
    row_before(source, start_byte).is_some_and(|row| !row.trim().is_empty())
}

/// True when nothing but whitespace follows `end_byte` on its row — the mirror
/// of [`is_trailing`], read off the comment's closing delimiter.
///
/// A comment with code after it on the same row annotates that code: the
/// `/* flag */` of `check(re, /* flag */ true)` describes `true`, not `re`.
pub fn closes_its_row(source: &str, end_byte: usize) -> bool {
    let Some(after) = source.get(end_byte..) else {
        return false;
    };
    let row = after.split(ROW_ENDS).next().unwrap_or_default();
    row.trim().is_empty()
}

/// The comment marker opening `raw`, used to keep doc and note blocks apart.
fn marker(raw: &str) -> &'static str {
    let trimmed = raw.trim_start();
    for candidate in ["///", "//!", "//", "--", "/**", "/*!", "/*", "<!--"] {
        if trimmed.starts_with(candidate) {
            return candidate;
        }
    }
    ""
}

/// Turn one run of comment tokens into a block of lines.
///
/// A blank row inside the run is kept as an empty line, so a rule reading
/// consecutive lines still sees the paragraph break the author wrote.
/// Fence state opens and closes within the block, never across two.
fn build_block(run: &[RawComment], source: &str) -> CommentBlock {
    let mut lines: Vec<BlockLine> = Vec::new();
    let mut reading = Reading::default();
    for comment in run {
        let gap = lines
            .last()
            .map_or(0..0, |last| last.line + 1..comment.line);
        for line in gap {
            let kind = classify("", &mut reading);
            lines.push(BlockLine {
                line,
                text: String::new(),
                kind,
            });
        }
        for (offset, raw_line) in comment.raw.lines().enumerate() {
            let text = strip_markers(raw_line);
            let kind = classify(&text, &mut reading);
            lines.push(BlockLine {
                line: comment.line + offset,
                text,
                kind,
            });
        }
    }
    let start = run.first().map(|comment| comment.start_byte);
    CommentBlock {
        line: run[0].line,
        column: run[0].column,
        lines,
        is_file_head: start.is_some_and(|start| opens_file(source, start)),
    }
}

/// The regions a block's lines are read through.
#[derive(Default)]
struct Reading {
    /// A Markdown fence is open around a transcribed sample.
    in_fence: bool,
    /// An `@example` section is open around its sample.
    /// The next block tag ends it, as does the block.
    in_example: bool,
}

/// Read what a marker-stripped `text` line holds, advancing `reading`.
fn classify(text: &str, reading: &mut Reading) -> LineKind {
    if opens_or_closes_fence(text) {
        reading.in_fence = !reading.in_fence;
        return LineKind::Structure;
    }
    if reading.in_fence {
        return LineKind::Code;
    }
    if is_tool_directive(text) || is_markdown_heading(text) {
        return LineKind::Structure;
    }
    if is_banner(text) {
        return LineKind::Banner;
    }
    if let Some(tag) = jsdoc_block_tag(text) {
        reading.in_example = tag.name == EXAMPLE_TAG;
        if tag.payload.is_empty() {
            return LineKind::Structure;
        }
        return if reading.in_example {
            LineKind::Code
        } else {
            LineKind::Prose
        };
    }
    if reading.in_example {
        return LineKind::Code;
    }
    LineKind::Prose
}

/// True when `text` is a Markdown code fence marker.
fn opens_or_closes_fence(text: &str) -> bool {
    text.starts_with("```") || text.starts_with("~~~")
}

/// How many repeats of one line-drawing character make a rule.
const RULE_RUN: usize = 3;

/// True when `text` is a Markdown ATX heading such as `### Examples`.
/// Its `#` run opens a title, not a rule, unless a rule also closes the line.
fn is_markdown_heading(text: &str) -> bool {
    let title = text.trim_start_matches('#');
    let level = text.len() - title.len();
    (1..=6).contains(&level)
        && title.starts_with(' ')
        && leading_rule_len(text.chars().rev()) < RULE_RUN
}

/// True when `text` is a section banner rather than a sentence.
///
/// A banner is framed by a rule — `RULE_RUN` or more repeats of one
/// line-drawing character at the start or the end of the line, as in
/// `─── Section ───`.
fn is_banner(text: &str) -> bool {
    leading_rule_len(text.chars()) >= RULE_RUN || leading_rule_len(text.chars().rev()) >= RULE_RUN
}

/// The length of the rule `chars` opens with, zero when it opens with none.
fn leading_rule_len(mut chars: impl Iterator<Item = char>) -> usize {
    let Some(first) = chars.next().filter(|c| is_rule_char(*c)) else {
        return 0;
    };
    1 + chars.take_while(|c| *c == first).count()
}

/// True for a character comment banners draw their rule with.
/// Sentence punctuation is left out, so a trailing `...` stays prose.
fn is_rule_char(c: char) -> bool {
    matches!(
        c,
        '-' | '=' | '_' | '*' | '#' | '~' | '+' | '\u{2500}'..='\u{259f}'
    )
}

/// Lay `comments` back out as the file they were read from, gaps left blank.
/// Lets a rule test state its comments once and still feed `merge` a source
/// whose blank rows line up with them.
#[cfg(test)]
pub(crate) fn source_of(comments: &[RawComment]) -> String {
    let mut rows: Vec<String> = Vec::new();
    for comment in comments {
        rows.resize(comment.line - 1, String::new());
        rows.push(comment.raw.clone());
    }
    rows.join("\n")
}

/// Strip the comment markers off one physical line.
pub fn strip_markers(raw_line: &str) -> String {
    let line = raw_line.trim();
    // why: an HTML comment's two markers are peeled off first.
    // Either can sit alone on a line, so neither is a prefix.
    let line = line.strip_prefix("<!--").unwrap_or(line);
    let line = line.strip_suffix("-->").unwrap_or(line).trim();
    line.trim_start_matches("///")
        .trim_start_matches("//!")
        .trim_start_matches("//")
        .trim_start_matches("--")
        .trim_start_matches("/**")
        .trim_start_matches("/*!")
        .trim_start_matches("/*")
        .trim_start_matches("*/")
        .trim_start_matches('*')
        .trim_end_matches("*/")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_comment(start_byte: usize, line: usize, raw: &str) -> RawComment {
        RawComment {
            start_byte,
            line,
            column: 1,
            raw: raw.into(),
            is_line: true,
        }
    }

    /// The `//` comment of every row of `source`, positions included.
    /// Any row end ends one. Lines count LF only, as git does.
    fn line_comments_of(source: &str) -> Vec<RawComment> {
        let mut comments = Vec::new();
        let mut byte = 0_usize;
        for row in source.split_inclusive(ROW_ENDS) {
            let text = row.trim_end_matches(ROW_ENDS);
            if let Some(column) = text.find("//") {
                comments.push(RawComment {
                    start_byte: byte.saturating_add(column),
                    line: source[..byte].matches('\n').count().saturating_add(1),
                    column: column.saturating_add(1),
                    raw: text[column..].to_string(),
                    is_line: true,
                });
            }
            byte = byte.saturating_add(row.len());
        }
        comments
    }

    /// The texts of the blocks `merge` finds in `source`.
    fn block_texts(source: &str) -> Vec<String> {
        let blocks = merge(line_comments_of(source), source);
        blocks.iter().map(CommentBlock::text).collect()
    }

    // A lone CR ends a row; git sees one line.
    #[test]
    fn rows_a_lone_cr_ends_form_blocks_as_lf_rows_do() {
        let source = "// one two\r// three four\rconst x = 1;\r// five";
        assert_eq!(block_texts(source), ["one two three four", "five"]);
        let labels = "let a = 1; // one\rlet b = 2; // two";
        assert_eq!(block_texts(labels), ["one", "two"]);
    }

    // Same text, same blocks, whatever ends its rows.
    #[test]
    fn row_ends_never_change_the_blocks_or_the_line_count() {
        const CODE_LINES: [&str; 6] = [
            "// one two three",
            "// four five",
            "",
            "const x = 1;",
            "const y = 2; // six seven",
            "    // eight nine",
        ];
        let mut cases: Vec<Vec<&str>> = vec![Vec::new()];
        let mut frontier = cases.clone();
        for _ in 0..4 {
            frontier = frontier
                .iter()
                .flat_map(|picked| CODE_LINES.map(|row| [picked.as_slice(), &[row]].concat()))
                .collect();
            cases.extend(frontier.iter().cloned());
        }
        for picked in &cases {
            for tail in ["", "\n"] {
                let lf = format!("{}{tail}", picked.join("\n"));
                let blocks = block_texts(&lf);
                let lines = crate::rules::file_size_limit::line_count(&lf);
                for end in ["\r\n", "\r"] {
                    let other = lf.replace('\n', end);
                    assert_eq!(block_texts(&other), blocks, "{other:?}");
                    let count = crate::rules::file_size_limit::line_count(&other);
                    assert_eq!(count, lines, "{other:?}");
                }
            }
        }
    }

    #[test]
    fn consecutive_line_comments_merge() {
        let blocks = merge(
            vec![
                line_comment(0, 1, "// one two"),
                line_comment(11, 2, "// three four"),
            ],
            "// one two\n// three four",
        );
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text(), "one two three four");
        assert_eq!(blocks[0].word_count(), 4);
    }

    #[test]
    fn blank_rows_keep_the_block_open() {
        let blocks = merge(
            vec![line_comment(0, 1, "// one"), line_comment(9, 4, "// two")],
            "// one\n\n\n// two",
        );
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text(), "one two");
        assert_eq!(blocks[0].word_count(), 2);
    }

    #[test]
    fn a_blank_row_stays_an_empty_line_of_the_block() {
        let blocks = merge(
            vec![line_comment(0, 1, "// one"), line_comment(8, 3, "// two")],
            "// one\n\n// two",
        );
        let rows: Vec<(usize, &str)> = blocks[0]
            .lines
            .iter()
            .map(|line| (line.line, line.text.as_str()))
            .collect();
        assert_eq!(rows, vec![(1, "one"), (2, ""), (3, "two")]);
    }

    #[test]
    fn a_row_of_code_splits_blocks() {
        let blocks = merge(
            vec![line_comment(0, 1, "// one"), line_comment(18, 3, "// two")],
            "// one\nlet x = 1;\n// two",
        );
        assert_eq!(blocks.len(), 2);
    }

    #[test]
    fn column_aligned_trailing_labels_stay_separate_blocks() {
        let source = "vec![\n    0x0001, // version\n    0x0002, // number of glyphs\n];";
        let blocks = merge(line_comments_of(source), source);
        assert_eq!(blocks.len(), 2);
    }

    #[test]
    fn a_trailing_comment_does_not_absorb_the_standalone_line_under_it() {
        let source = "let x = 1; // sets the seed\n           // and the rest is prose";
        let blocks = merge(line_comments_of(source), source);
        assert_eq!(blocks.len(), 2);
    }

    #[test]
    fn different_markers_split_blocks() {
        let blocks = merge(
            vec![
                line_comment(0, 1, "/// doc"),
                line_comment(11, 2, "// note"),
            ],
            "/// doc\n// note",
        );
        assert_eq!(blocks.len(), 2);
    }

    #[test]
    fn doc_comment_lines_merge() {
        let blocks = merge(
            vec![
                line_comment(0, 1, "/// one two"),
                line_comment(12, 2, "/// three"),
            ],
            "/// one two\n/// three",
        );
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text(), "one two three");
    }

    #[test]
    fn block_comment_lines_carry_their_own_rows() {
        let blocks = merge(
            vec![RawComment {
                start_byte: 0,
                line: 4,
                column: 1,
                raw: "/* one\n   two */".into(),
                is_line: false,
            }],
            "\n\n\n/* one\n   two */",
        );
        assert_eq!(blocks[0].lines.len(), 2);
        assert_eq!(blocks[0].lines[1].line, 5);
        assert_eq!(blocks[0].text(), "one two");
    }

    #[test]
    fn fenced_code_stays_in_the_block_and_is_marked_as_code() {
        let blocks = merge(
            vec![
                line_comment(0, 1, "/// Example follows."),
                line_comment(21, 2, "/// ```"),
                line_comment(29, 3, "/// let value = compute(one, two);"),
                line_comment(64, 4, "/// ```"),
            ],
            "/// Example follows.\n/// ```\n/// let value = compute(one, two);\n/// ```",
        );
        assert_eq!(
            blocks[0].text(),
            "Example follows. ``` let value = compute(one, two); ```"
        );
        let kinds: Vec<LineKind> = blocks[0].lines.iter().map(|line| line.kind).collect();
        assert_eq!(
            kinds,
            vec![
                LineKind::Prose,
                LineKind::Structure,
                LineKind::Code,
                LineKind::Structure
            ]
        );
    }

    #[test]
    fn fence_state_does_not_leak_into_the_next_block() {
        let source = "/// ```\n/// let value = 1;\nfn f() {}\n/// Reads the value.";
        let blocks = merge(
            vec![
                line_comment(0, 1, "/// ```"),
                line_comment(8, 2, "/// let value = 1;"),
                line_comment(38, 4, "/// Reads the value."),
            ],
            source,
        );
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1].lines[0].kind, LineKind::Prose);
    }

    #[test]
    fn a_section_banner_is_a_banner() {
        let blocks = merge(
            vec![line_comment(
                0,
                1,
                "// ─── Attach / Detach gamme-product ──────────────",
            )],
            "// ─── Attach / Detach gamme-product ──────────────",
        );
        assert_eq!(blocks[0].lines[0].kind, LineKind::Banner);
        assert_eq!(blocks[0].word_count(), 0);
    }

    #[test]
    fn a_markdown_heading_is_structure_not_a_banner() {
        let raw = "/// ### Examples";
        let blocks = merge(vec![line_comment(0, 1, raw)], raw);
        assert_eq!(blocks[0].lines[0].kind, LineKind::Structure);
        assert_eq!(blocks[0].word_count(), 0);
    }

    #[test]
    fn a_heading_closed_by_a_rule_is_a_banner() {
        let raw = "// ### Section ###";
        let blocks = merge(vec![line_comment(0, 1, raw)], raw);
        assert_eq!(blocks[0].lines[0].kind, LineKind::Banner);
    }

    #[test]
    fn a_tool_directive_line_is_structure() {
        let raw = "// comply-ignore: no-try-statements — one bad row must not abort the import.";
        let blocks = merge(vec![line_comment(0, 1, raw)], raw);
        assert_eq!(blocks[0].lines[0].kind, LineKind::Structure);
        assert_eq!(blocks[0].word_count(), 0);
    }

    #[test]
    fn an_ellipsis_does_not_make_a_banner() {
        let raw = "// Waits for the pool to drain...";
        let blocks = merge(vec![line_comment(0, 1, raw)], raw);
        assert_eq!(blocks[0].lines[0].kind, LineKind::Prose);
    }

    #[test]
    fn a_bare_block_tag_frames_its_section_and_an_example_body_is_code() {
        let raw = "/**\n * Summary here.\n * @example\n * doSomething();\n * more();\n */";
        let blocks = merge(
            vec![RawComment {
                start_byte: 0,
                line: 1,
                column: 1,
                raw: raw.into(),
                is_line: false,
            }],
            raw,
        );
        assert_eq!(
            blocks[0].text(),
            "Summary here. @example doSomething(); more();"
        );
        let kinds: Vec<LineKind> = blocks[0].lines.iter().map(|line| line.kind).collect();
        assert_eq!(
            kinds,
            vec![
                LineKind::Prose,
                LineKind::Prose,
                LineKind::Structure,
                LineKind::Code,
                LineKind::Code,
                LineKind::Code,
            ]
        );
    }

    #[test]
    fn a_block_tag_ends_the_example_section_before_it() {
        let raw = "/**\n * @example\n * doSomething();\n * @param value The amount to add.\n */";
        let blocks = merge(
            vec![RawComment {
                start_byte: 0,
                line: 1,
                column: 1,
                raw: raw.into(),
                is_line: false,
            }],
            raw,
        );
        assert_eq!(blocks[0].lines[3].kind, LineKind::Prose);
    }

    #[test]
    fn block_tags_are_recognized_by_shape() {
        let tag = jsdoc_block_tag("@param value The amount to add.").expect("a tag");
        assert_eq!(tag.name, "param");
        assert_eq!(tag.payload, "value The amount to add.");
        assert_eq!(jsdoc_block_tag("@example").expect("a tag").payload, "");
        assert_eq!(
            jsdoc_block_tag("@typeParam").expect("a tag").name,
            "typeParam"
        );
        assert!(jsdoc_block_tag("Reads the @param tag.").is_none());
        assert!(jsdoc_block_tag("@ ").is_none());
    }

    #[test]
    fn html_comment_markers_are_stripped() {
        let raw = "<!-- the header row\n     and its actions -->";
        let blocks = merge(
            vec![RawComment {
                start_byte: 0,
                line: 1,
                column: 1,
                raw: raw.into(),
                is_line: false,
            }],
            raw,
        );
        assert_eq!(blocks[0].text(), "the header row and its actions");
    }

    #[test]
    fn doc_comment_markers_are_recognized() {
        for doc in ["/// outer", "//! inner", "/** jsdoc */", "/*! banner */"] {
            assert!(is_doc_comment(doc), "not detected: {doc}");
        }
        assert!(!is_doc_comment("// plain"));
        assert!(!is_doc_comment("/* plain */"));
    }

    #[test]
    fn tool_directives_are_recognized_at_the_body_start() {
        assert!(is_tool_directive("eslint-disable-next-line no-console"));
        assert!(is_tool_directive(
            "@ts-expect-error the upstream types are wrong"
        ));
        assert!(is_tool_directive("Prettier-Ignore"));
        assert!(!is_tool_directive("the eslint-disable above is temporary"));
    }

    #[test]
    fn punctuation_runs_and_markup_are_not_words() {
        for token in [
            "«",
            "»",
            "—",
            "───",
            "|",
            "<div",
            "class=\"palette\"",
            "{width:2rem}",
        ] {
            assert!(!is_word(token), "counted as a word: {token}");
        }
        for token in [
            "Report",
            "vide",
            "docs/agents/frontend-patterns.md",
            "register()",
        ] {
            assert!(is_word(token), "not counted as a word: {token}");
        }
    }

    #[test]
    fn numeric_literals_are_not_words() {
        for token in [
            "0x00010000",
            "0x0001000a,",
            "0b1010_0110",
            "0o777",
            "1024u32.",
        ] {
            assert!(!is_word(token), "counted as a word: {token}");
        }
        for token in ["64-bit", "u32", "x86"] {
            assert!(is_word(token), "not counted as a word: {token}");
        }
    }

    #[test]
    fn a_fenced_sample_costs_the_block_nothing() {
        let source = "\
// Splits the area.
// ```rust
// let layout = Layout::default()
//     .constraints(sizes)
//     .split(area);
// ```";
        let blocks = merge(line_comments_of(source), source);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].word_count(), 3);
    }

    #[test]
    fn an_unterminated_fence_ends_with_its_block() {
        let source = "\
// ```rust
// let layout = Layout::default();
fn f() {}
// Reads the layout back out again.";
        let blocks = merge(line_comments_of(source), source);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].word_count(), 0);
        assert_eq!(blocks[1].word_count(), 6);
    }

    #[test]
    fn license_banner_is_detected() {
        let blocks = merge(
            vec![line_comment(0, 1, "// Copyright 2026 the authors")],
            "// Copyright 2026 the authors",
        );
        assert!(blocks[0].is_license());
    }

    // The header opens the file, after a shebang at most.
    #[test]
    fn a_license_header_opening_the_file_is_a_license() {
        for source in [
            "#!/usr/bin/env node\n// Copyright 2026 the authors\n// Kept words.",
            "// Fixture library.\n// SPDX-License-Identifier: MIT",
        ] {
            let blocks = merge(line_comments_of(source), source);
            assert!(!blocks.is_empty(), "{source}");
            assert!(blocks.iter().all(CommentBlock::is_license), "{source}");
        }
        let source = "\n/*\n * Licensed to the Apache Software Foundation.\n */";
        let header = RawComment {
            start_byte: 1,
            line: 2,
            column: 1,
            raw: source[1..].into(),
            is_line: false,
        };
        assert!(merge(vec![header], source)[0].is_license());
    }

    // A marker lower down, or after code, exempts nothing.
    #[test]
    fn a_misplaced_license_marker_is_no_license() {
        for source in [
            "// Explains the module.\n// Copyright 2026 the authors",
            "fn f() {}\n// Copyright 2026 the authors",
            "fn f() {}\n// SPDX-License-Identifier: MIT",
        ] {
            let blocks = merge(line_comments_of(source), source);
            assert!(!blocks.iter().any(CommentBlock::is_license), "{source}");
        }
    }
}
