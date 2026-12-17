//! sql-no-drop-column-without-expand — Rust backend.

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::backend::{AstCheck, CheckCtx};
use crate::rules::sql_helpers::{RUST_STRING_KINDS, is_sql_ddl};
use crate::rules::walker::collect_nodes_of_kinds;

#[derive(Debug)]
pub struct Check;

impl AstCheck for Check {
    fn prefilter_ascii_case_insensitive(&self) -> Option<&'static [&'static str]> {
        Some(&["drop column"])
    }

    fn check(&self, ctx: &CheckCtx, tree: &tree_sitter::Tree) -> Vec<Diagnostic> {
        if super::file_marks_deprecation(ctx.source) {
            return Vec::new();
        }
        let source_bytes = ctx.source.as_bytes();
        let mut diagnostics = Vec::new();
        for node in collect_nodes_of_kinds(tree, RUST_STRING_KINDS) {
            let Ok(text) = node.utf8_text(source_bytes) else {
                continue;
            };
            if !is_sql_ddl(text) {
                continue;
            }
            if !super::sql_drops_column(text) {
                continue;
            }
            diagnostics.push(Diagnostic::at_node(
                ctx.path,
                &node,
                super::META.id,
                "DROP COLUMN without a prior deprecation release breaks running deploys — deprecate first, drop later.".into(),
                Severity::Error,
            ));
        }
        diagnostics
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

    fn run(src: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, src, "t.rs")
    }

    #[test]
    fn flags_bare_drop_column() {
        let src = r#"fn f() { let m = "ALTER TABLE account DROP COLUMN legacy_flag;"; }"#;
        assert_eq!(run(src).len(), 1);
    }

    /// The prefilter must stay a necessary condition of `sql_drops_column`:
    /// every flagged literal contains it under ASCII case folding.
    #[test]
    fn declares_case_insensitive_drop_column_prefilter() {
        let needles = Check.prefilter_ascii_case_insensitive();
        assert_eq!(needles, Some(&["drop column"][..]));
        for literal in [
            "ALTER TABLE account DROP COLUMN legacy_flag;",
            "alter table account drop column legacy_flag;",
            "Alter Table account Drop Column legacy_flag;",
        ] {
            assert!(super::super::sql_drops_column(literal), "{literal}");
            let folded = literal.to_ascii_lowercase();
            assert!(
                needles.unwrap().iter().any(|n| folded.contains(n)),
                "{literal}"
            );
        }
    }

    #[test]
    fn flags_lowercase_drop_column() {
        let src = r#"fn f() { let m = "alter table account drop column legacy_flag;"; }"#;
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn allows_with_deprecation_marker() {
        let src = "// expand-contract complete\nfn f() { let m = \"ALTER TABLE account DROP COLUMN legacy_flag;\"; }";
        assert!(run(src).is_empty());
    }
}
