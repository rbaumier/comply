mod oxc_typescript;
mod rust;
mod sql_text;

use crate::diagnostic::Severity;
use crate::files::Language;
use crate::rules::RuleDef;
use crate::rules::backend::Backend;
use crate::rules::comment_blocks::{self, RawComment};
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "comment-max-block-words",
    description: "Comment block exceeds the configured word budget.",
    remediation: "Trim the block — past the budget a comment stops being read, doc comment or not.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["code-quality"],

    skip_in_test_dir: false,
    skip_in_relaxed_dir: false,
};

pub fn register() -> RuleDef {
    RuleDef {
        meta: META,
        backends: vec![
            (Language::TypeScript, Backend::Oxc(Box::new(oxc_typescript::Check))),
            (Language::JavaScript, Backend::Oxc(Box::new(oxc_typescript::Check))),
            (Language::Tsx, Backend::Oxc(Box::new(oxc_typescript::Check))),
            (Language::Rust, Backend::TreeSitter(Box::new(rust::Check))),
            (Language::Sql, Backend::Text(Box::new(sql_text::Check))),
        ],
    }
}

/// A block over budget: where it starts and how many words it holds.
pub(crate) struct Flag {
    pub line: usize,
    pub column: usize,
    pub words: usize,
    /// Bytes of the block's whole lines.
    pub span: Option<(usize, usize)>,
}

/// Flag every merged block holding more than `max` words.
/// License banners are exempt: their length is fixed by the license.
pub(crate) fn flagged_blocks(comments: Vec<RawComment>, source: &str, max: usize) -> Vec<Flag> {
    comment_blocks::merge(comments, source)
        .into_iter()
        .filter(|block| block.exceeds_budget(max))
        .map(|block| {
            let last = block.lines.last().map_or(block.line, |line| line.line);
            Flag {
                line: block.line,
                column: block.column,
                words: block.word_count(),
                span: lines_span(source, block.line, last),
            }
        })
        .collect()
}

/// Bytes of lines `first` to `last` of `source`, newlines kept.
/// Lines count from 1; `None` past the end.
fn lines_span(source: &str, first: usize, last: usize) -> Option<(usize, usize)> {
    let breaks = memchr::memchr_iter(b'\n', source.as_bytes());
    let mut starts = std::iter::once(0).chain(breaks.map(|at| at.saturating_add(1)));
    let start = starts.nth(first.checked_sub(1)?)?;
    let end = starts.nth(last.checked_sub(first)?).unwrap_or(source.len());
    Some((start, end.saturating_sub(start)))
}

/// How [`message`] opens.
const OPENING: &str = "Comment block spans ";

/// The diagnostic message for a block of `words` under budget `max`.
pub(crate) fn message(words: usize, max: usize) -> String {
    format!("{OPENING}{words} words (max {max}). Split it or cut the detail.")
}

/// The word count a [`message`] reports.
pub(crate) fn words_in(message: &str) -> Option<usize> {
    let rest = message.strip_prefix(OPENING)?;
    rest.split_once(' ')?.0.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(start_byte: usize, line: usize, raw: &str) -> RawComment {
        RawComment { start_byte, line, column: 1, raw: raw.into(), is_line: true }
    }

    #[test]
    fn a_flag_spans_the_whole_lines_of_its_block() {
        let source = "let a = 1;\n// a b c\n// d e f\nlet b = 2;\n";
        let comments = vec![comment(11, 2, "// a b c"), comment(20, 3, "// d e f")];
        let flags = flagged_blocks(comments, source, 5);
        let (start, len) = flags[0].span.expect("a span");
        assert_eq!(&source[start..start + len], "// a b c\n// d e f\n");
        assert_eq!(lines_span("x\ny", 2, 2), Some((2, 1)));
        assert_eq!(lines_span("x\n", 3, 3), None);
    }

    #[test]
    fn a_message_gives_back_its_word_count() {
        assert_eq!(words_in(&message(45, 30)), Some(45));
        assert_eq!(words_in("Other text."), None);
    }

    #[test]
    fn merges_consecutive_line_comments() {
        let comments = vec![comment(0, 1, "// a b c"), comment(9, 2, "// d e f")];
        let source = comment_blocks::source_of(&comments);
        let flags = flagged_blocks(comments, &source, 5);
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0].line, 1);
        assert_eq!(flags[0].words, 6);
    }

    #[test]
    fn a_blank_line_gap_shares_one_budget() {
        let comments = vec![comment(0, 1, "// a b c"), comment(9, 3, "// d e f")];
        let source = comment_blocks::source_of(&comments);
        assert_eq!(flagged_blocks(comments, &source, 5).len(), 1);
    }

    #[test]
    fn a_line_of_code_starts_a_new_budget() {
        let comments = vec![comment(0, 1, "// a b c"), comment(20, 3, "// d e f")];
        assert!(flagged_blocks(comments, "// a b c\nlet x = 1;\n// d e f", 5).is_empty());
    }

    #[test]
    fn doc_comments_count_too() {
        let comments = vec![comment(0, 1, "/// one two three four five six")];
        let source = comment_blocks::source_of(&comments);
        assert_eq!(flagged_blocks(comments, &source, 3).len(), 1);
    }

    #[test]
    fn license_banner_is_exempt() {
        let comments =
            vec![comment(0, 1, "// Copyright 2026 the authors under the terms of the license")];
        let source = comment_blocks::source_of(&comments);
        assert!(flagged_blocks(comments, &source, 3).is_empty());
    }
}
