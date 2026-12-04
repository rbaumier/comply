//! sql-no-reserved-keyword-identifiers — Rust backend.

use super::ReservedHit;
use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::backend::{AstCheck, CheckCtx};
use crate::rules::rust_helpers::is_test_only;
use crate::rules::sql_helpers::{RUST_STRING_KINDS, is_sql_ddl};

#[derive(Debug)]
pub struct Check;

impl AstCheck for Check {
    fn interested_kinds(&self) -> Option<&'static [&'static str]> {
        Some(RUST_STRING_KINDS)
    }

    fn visit_node(
        &self,
        node: tree_sitter::Node,
        ctx: &CheckCtx,
        _state: Option<&mut dyn std::any::Any>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let source_bytes = ctx.source.as_bytes();
        let Ok(text) = node.utf8_text(source_bytes) else {
            return;
        };
        if !is_sql_ddl(text) {
            return;
        }
        if is_test_only(node, ctx) {
            return;
        }
        for hit in super::find_reserved_hits(text) {
            let message = match hit {
                ReservedHit::Table(name) => {
                    format!("`{name}` is a PostgreSQL reserved word — rename the table.")
                }
                ReservedHit::Column(name) => {
                    format!("Column `{name}` is a PostgreSQL reserved word — rename it.")
                }
            };
            diagnostics.push(Diagnostic::at_node(
                ctx.path,
                &node,
                super::META.id,
                message,
                Severity::Error,
            ));
        }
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
    fn flags_table_named_user() {
        let src = r#"fn f() { let m = "CREATE TABLE user (id INT);"; }"#;
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn allows_non_reserved() {
        let src = r#"fn f() { let m = "CREATE TABLE account (id INT);"; }"#;
        assert!(run(src).is_empty());
    }
}
