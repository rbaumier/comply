//! no-duplicate-string — Vue SFC backend.

use crate::diagnostic::Diagnostic;
use crate::rules::backend::{AstCheck, CheckCtx};
use crate::rules::sql_helpers::TS_STRING_KINDS;
use crate::rules::walker::collect_nodes_of_kinds;

#[derive(Debug)]
pub struct Check;

impl AstCheck for Check {
    fn check(&self, ctx: &CheckCtx, _tree: &tree_sitter::Tree) -> Vec<Diagnostic> {
        let scripts = ctx.vue_ts_scripts();
        if scripts.is_empty() {
            return Vec::new();
        }
        let min_length = ctx.config.threshold("no-duplicate-string", "min_length", ctx.lang);
        let min_occurrences = ctx
            .config
            .threshold("no-duplicate-string", "min_occurrences", ctx.lang);
        // Count occurrences across ALL <script> blocks of this SFC so
        // a string used in both the regular `<script>` and in
        // `<script setup>` counts as two.
        let mut occurrences = super::Occurrences::default();
        let inner_trees = scripts
            .iter()
            .filter_map(|script| script.tree.as_ref().map(|tree| (&script.block, tree)));
        for (block, inner_tree) in inner_trees {
            let source_bytes = block.text.as_bytes();
            for node in collect_nodes_of_kinds(inner_tree, TS_STRING_KINDS) {
                let Ok(raw) = node.utf8_text(source_bytes) else {
                    continue;
                };
                let content = super::strip_string_delimiters(raw);
                if content.chars().count() < min_length {
                    continue;
                }
                if super::should_ignore_string_node(node, source_bytes) {
                    continue;
                }
                let pos = node.start_position();
                let file_row = pos.row + block.start_row;
                let file_col = if pos.row == 0 {
                    pos.column + block.start_column
                } else {
                    pos.column
                };
                occurrences
                    .entry(content.to_string())
                    .or_default()
                    .push((file_row + 1, file_col + 1));
            }
        }
        super::emit(ctx, &occurrences, min_occurrences)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::{Language, SourceFile};
    use std::path::PathBuf;

    fn run(source: &str) -> Vec<Diagnostic> {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_vue_updated::language())
            .expect("vue grammar");
        let tree = parser.parse(source, None).expect("parser");
        let file = SourceFile {
            path: PathBuf::from("t.vue"),
            language: Language::Vue,
        };
        Check.check(
            &crate::rules::backend::CheckCtx::for_test(&file.path, source),
            &tree,
        )
    }

    #[test]
    fn flags_duplicate_string_in_vue_script() {
        let src = "<script>\nconst a = \"hello world\";\nconst b = \"hello world\";\nconst c = \"hello world\";\n</script>";
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn does_not_flag_short_string() {
        let src =
            "<script>\nconst a = \"short\";\nconst b = \"short\";\nconst c = \"short\";\n</script>";
        assert!(run(src).is_empty());
    }

    #[test]
    fn counts_occurrences_across_script_blocks() {
        // Two occurrences in `<script>` plus one in `<script setup>` reach the
        // threshold of three only when both blocks are counted together.
        let src = concat!(
            "<script>\nconst a = \"hello world\";\nconst b = \"hello world\";\n</script>\n",
            "<script setup>\nconst c = \"hello world\";\n</script>",
        );
        let diagnostics = run(src);
        assert_eq!(diagnostics.len(), 1);
    }
}
