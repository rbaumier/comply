//! comment-prose-quality — Rust backend.

use crate::diagnostic::Diagnostic;
use crate::rules::backend::{AstCheck, CheckCtx};
use crate::rules::comment_blocks::CommentSpan;
use crate::rules::rust_helpers;

#[derive(Debug)]
pub struct Check;

/// The comments of one file in walk order, read once the walk is over: the
/// lexical-illusion and code-fence checks carry state from one comment line to
/// the next.
#[derive(Default)]
struct State {
    /// Whether the file has a parse error, read on the first visited comment.
    has_parse_error: Option<bool>,
    comments: Vec<CommentSpan>,
}

impl AstCheck for Check {
    fn interested_kinds(&self) -> Option<&'static [&'static str]> {
        Some(&["line_comment", "block_comment"])
    }

    fn create_state(&self) -> Option<Box<dyn std::any::Any>> {
        Some(Box::new(State::default()))
    }

    fn visit_node(
        &self,
        node: tree_sitter::Node,
        _ctx: &CheckCtx,
        state: Option<&mut dyn std::any::Any>,
        _diagnostics: &mut Vec<Diagnostic>,
    ) {
        let collected = state.unwrap().downcast_mut::<State>().unwrap();
        // A comment recovered inside an ERROR region is not linted, nor does
        // it break the line-to-line state of the comments around it.
        let has_parse_error = *collected
            .has_parse_error
            .get_or_insert_with(|| rust_helpers::root_node(node).has_error());
        if has_parse_error && rust_helpers::is_in_parse_error(node) {
            return;
        }
        collected.comments.push(CommentSpan::of(&node));
    }

    fn finish(
        &self,
        ctx: &CheckCtx,
        state: Option<Box<dyn std::any::Any>>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let collected = *state.unwrap().downcast::<State>().unwrap();
        let spans: Vec<(&str, usize)> = collected
            .comments
            .into_iter()
            .filter_map(|comment| Some((comment.text(ctx.source)?, comment.row)))
            .collect();
        diagnostics.extend(super::lint_comment_spans(ctx, &spans));
    }
}

#[cfg(test)]
impl crate::rules::test_helpers::RunRule for Check {
    fn meta(&self) -> &'static crate::rules::meta::RuleMeta {
        &super::META
    }
    fn execute_with_ctx(
        &self,
        src: &str,
        path: &std::path::Path,
        project: &crate::project::ProjectCtx,
        file: &crate::rules::file_ctx::FileCtx,
    ) -> Vec<crate::diagnostic::Diagnostic> {
        crate::rules::test_helpers::run_ast_check(self, src, path, project, file)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn run(source: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, source, "t.rs")
    }

    /// Lint through the engine's multiplexed walk, which descends into
    /// parse-error regions where `run`'s `walk_tree` does not.
    fn engine_lines(src: &str) -> Vec<usize> {
        crate::engine::lint_in_memory(
            std::path::Path::new("src/lib.rs"),
            crate::files::Language::Rust,
            src,
            crate::config::default_static_config(),
            None,
        )
        .iter()
        .filter(|d| d.rule_id.as_ref() == super::super::META.id)
        .map(|d| d.line)
        .collect()
    }

    #[test]
    fn engine_skips_comment_inside_parse_error_region() {
        let src = "impl @@ {\n    // This is somewhat hacky.\n    fn a() {}\n}\n}}} ((( \n// Handles various cases.\nlet = = ;\n";
        assert_eq!(engine_lines(src), vec![2]);
    }

    #[test]
    fn flags_weasel_word_in_line_comment() {
        let diags = run("// This is somewhat hacky.\nfn f() {}");
        assert_eq!(diags.len(), 1);
    }

    #[test]
    fn allows_rust_doc_comments() {
        // `//!` markers should not trigger lexical illusion on `!`.
        let src = "//! Module doc.\n//!\n//! More details here.\nfn f() {}";
        assert!(run(src).is_empty());
    }

    #[test]
    fn allows_rust_item_doc_comments() {
        let src = "/// Function doc.\n///\n/// More details.\nfn f() {}";
        assert!(run(src).is_empty());
    }

    #[test]
    fn allows_weasel_in_doc_comment() {
        let src = "/// Handles many concurrent connections.\nfn f() {}";
        assert!(run(src).iter().all(|d| !d.message.contains("Weasel")));
    }

    #[test]
    fn allows_passive_in_doc_comment() {
        let src = "/// The buffer is used to store data.\nfn f() {}";
        assert!(run(src).iter().all(|d| !d.message.contains("Passive")));
    }

    #[test]
    fn flags_weasel_in_inline_comment() {
        let src = "// This is somewhat hacky.\nfn f() {}";
        assert!(run(src).iter().any(|d| d.message.contains("Weasel")));
    }

    // Regression for #6463: `basically`, `really`, and `literally` were removed
    // from WEASEL_WORDS because `banned-comment-words` already flags them at
    // Error severity; keeping them here double-reported the same word. An inline
    // comment containing one must now produce no comment-prose-quality warning.
    #[test]
    fn does_not_double_report_deduped_words_issue_6463() {
        assert!(run("// basically: repr as i64 == -1\nfn f() {}").is_empty());
        assert!(run("// really just a thin shim\nfn f() {}").is_empty());
        assert!(run("// literally the same layout\nfn f() {}").is_empty());
    }

    // A weasel word that remains in WEASEL_WORDS still fires, proving the list
    // itself is intact after the #6463 dedup.
    #[test]
    fn still_flags_other_weasel_word() {
        let diags = run("// Handles various edge cases here.\nfn f() {}");
        assert!(diags.iter().any(|d| d.message.contains("various")));
    }

    #[test]
    fn allows_doc_code_block() {
        let src = "/// ```\n/// }\n/// }\n/// ```\nfn f() {}";
        assert!(run(src).iter().all(|d| !d.message.contains("Lexical")));
    }

    // Regression for #6328: each `///` line is a separate tree-sitter node, so a
    // ```abnf fence opened on one node must keep the enclosed cross-line
    // repetition (`dotted-key` ... `dotted-key`) exempt on the following nodes.
    #[test]
    fn allows_abnf_fence_across_separate_doc_nodes() {
        let src = "/// ```abnf\n\
                   /// key = simple-key / dotted-key\n\
                   /// dotted-key = simple-key 1*( dot-sep simple-key )\n\
                   /// ```\nfn f() {}";
        assert!(
            !run(src)
                .iter()
                .any(|d| d.message.contains("Lexical illusion")),
            "{:?}",
            run(src)
        );
    }

    // A genuine doubled word across two adjacent prose `///` lines outside any
    // fence must still be flagged — proves the fence persistence didn't disable
    // the lexical-illusion check.
    #[test]
    fn flags_lexical_illusion_outside_fence() {
        let src = "/// This handles the\n/// the processing step.\nfn f() {}";
        let diags = run(src);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("Lexical illusion"));
    }

    // An unclosed fence in one doc block must not leak into a later,
    // non-contiguous block: the gap resets the fence so a real cross-line
    // illusion in the second block still flags.
    #[test]
    fn fence_state_resets_across_node_gap() {
        let src = "/// ```\n\
                   /// some code line\n\
                   fn a() {}\n\
                   \n\
                   /// This handles the\n\
                   /// the processing step.\nfn b() {}";
        let count = run(src)
            .iter()
            .filter(|d| d.message.contains("Lexical illusion"))
            .count();
        assert_eq!(count, 1);
    }

    #[test]
    fn allows_rustdoc_heading_echo() {
        let src = "/// # Panics\n/// Panics if the buffer is empty.\nfn f() {}";
        assert!(
            !run(src)
                .iter()
                .any(|d| d.message.contains("Lexical illusion"))
        );
        let src = "/// # Returns\n/// Returns `None` if not found.\nfn f() {}";
        assert!(
            !run(src)
                .iter()
                .any(|d| d.message.contains("Lexical illusion"))
        );
        let src = "/// # Errors\n/// Errors if the input is invalid.\nfn f() {}";
        assert!(
            !run(src)
                .iter()
                .any(|d| d.message.contains("Lexical illusion"))
        );
    }
}
