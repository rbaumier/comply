//! yaml-no-unicode-line-break tree-sitter backend (YAML AST).
//!
//! In a quoted scalar, it only changes that scalar's text.
//! Anywhere else, kubectl and comply read different documents.

use std::sync::Arc;

use tree_sitter::Node;

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::backend::{AstCheck, CheckCtx};

/// Line breaks for YAML 1.1, plain characters for YAML 1.2.
const UNICODE_BREAKS: [char; 3] = ['\u{85}', '\u{2028}', '\u{2029}'];

pub struct Check;

impl AstCheck for Check {
    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["\u{85}", "\u{2028}", "\u{2029}"])
    }

    // One finding per line at most; the source bounds them.
    fn check(&self, ctx: &CheckCtx, tree: &tree_sitter::Tree) -> Vec<Diagnostic> {
        let root = tree.root_node();
        let mut diagnostics = Vec::new();
        let mut line_start = 0usize;
        for line in ctx.source.split_inclusive('\n') {
            if let Some(span) = first_bare_break(root, line, line_start) {
                diagnostics.push(Diagnostic::at_offset(
                    Arc::clone(&ctx.path_arc),
                    ctx.source,
                    span,
                    super::META.id,
                    "YAML 1.1 loaders, kubectl among them, break the line here; comply does not.".into(),
                    Severity::Error,
                ));
            }
            line_start = line_start.saturating_add(line.len());
        }
        diagnostics
    }
}

/// Offset and width of the first unquoted break in `line`.
/// `start` is the offset of `line` in the source.
fn first_bare_break(root: Node, line: &str, start: usize) -> Option<(usize, usize)> {
    line.char_indices()
        .filter(|(_, c)| UNICODE_BREAKS.contains(c))
        .map(|(index, c)| (start.saturating_add(index), c.len_utf8()))
        .find(|&(offset, width)| !is_quoted(root, offset, offset.saturating_add(width)))
}

/// Whether bytes `start..end` sit in a quoted scalar.
fn is_quoted(root: Node, start: usize, end: usize) -> bool {
    let innermost = root.descendant_for_byte_range(start, end);
    std::iter::successors(innermost, |node| node.parent())
        .any(|node| matches!(node.kind(), "double_quote_scalar" | "single_quote_scalar"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(source: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule_by_id(super::super::META.id, source, "cm.yaml")
    }

    const CONFIG_MAP: &str = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: c\ndata:\n  a: b\n";

    #[test]
    fn flags_line_separators_used_as_line_breaks() {
        let found = run(&CONFIG_MAP.replace('\n', "\u{2028}"));
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].line, found[0].column), (1, 15));
    }

    #[test]
    fn flags_next_lines_used_as_line_breaks() {
        assert_eq!(run(&CONFIG_MAP.replace('\n', "\u{85}")).len(), 1);
    }

    #[test]
    fn flags_each_line_holding_a_break_outside_quotes() {
        // Each break: quoted twice, then plain and in a comment.
        for mark in ['\u{85}', '\u{2028}', '\u{2029}'] {
            let yaml = format!("a: \"x{mark}y\"\nb: 'x{mark}y'\nc: x{mark}y\n# x{mark}y\n");
            let lines: Vec<usize> = run(&yaml).iter().map(|diag| diag.line).collect();
            assert_eq!(lines, [3, 4], "{mark:?}");
        }
    }

    #[test]
    fn allows_plain_newlines() {
        assert!(run(CONFIG_MAP).is_empty());
    }
}
