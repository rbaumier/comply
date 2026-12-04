//! sql-advisory-lock-prefer-xact — Rust backend.

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::backend::{AstCheck, CheckCtx};
use crate::rules::rust_helpers::is_test_only;
use crate::rules::sql_helpers::RUST_STRING_KINDS;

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
        if !super::uses_session_advisory_lock(text) {
            return;
        }
        if is_test_only(node, ctx) {
            return;
        }
        diagnostics.push(Diagnostic::at_node(
            ctx.path,
            &node,
            super::META.id,
            "Use `pg_advisory_xact_lock()` instead of `pg_advisory_lock()` — \
             it releases automatically at transaction end."
                .into(),
            Severity::Error,
        ));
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
    fn flags_session_lock() {
        let src = r#"fn f() { let q = "SELECT pg_advisory_lock(123)"; }"#;
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn allows_xact_lock() {
        let src = r#"fn f() { let q = "SELECT pg_advisory_xact_lock(123)"; }"#;
        assert!(run(src).is_empty());
    }

    // Regression for #287: a session-level lock is the only variant that can
    // span a CREATE DATABASE (which cannot run inside a transaction block) — an
    // xact lock would be released before it runs.
    #[test]
    fn allows_session_lock_spanning_create_database() {
        let src = r##"fn f() { let q = r#"psql -c "SELECT pg_advisory_lock(6210)" -c "CREATE DATABASE worker_db TEMPLATE shared_template""#; }"##;
        assert!(run(src).is_empty(), "{:?}", run(src));
    }
}
