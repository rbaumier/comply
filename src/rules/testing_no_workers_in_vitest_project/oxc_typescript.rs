//! Worker limits inside an inline Vitest project entry.
//! An entry is any array element of a config file.

use crate::diagnostic::{Diagnostic, Severity};
use crate::oxc_helpers::byte_offset_to_line_col;
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use crate::rules::testing_no_retry::is_config_file;
use oxc_semantic::{AstNode, Semantic};
use std::sync::Arc;

pub struct Check;

const WORKER_KEYS: &[&str] = &["maxWorkers", "minWorkers"];

/// `{ test: { <node> } }` sitting directly in an array.
fn is_in_project_entry(node: &AstNode, semantic: &Semantic) -> bool {
    let nodes = semantic.nodes();
    let test_block = nodes.parent_node(node.id());
    let test_prop = nodes.parent_node(test_block.id());
    let AstKind::ObjectProperty(prop) = test_prop.kind() else {
        return false;
    };
    if prop.key.static_name().is_none_or(|name| name != "test") {
        return false;
    }
    let entry = nodes.parent_node(test_prop.id());
    matches!(
        nodes.parent_node(entry.id()).kind(),
        AstKind::ArrayExpression(_)
    )
}

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::ObjectProperty]
    }

    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(WORKER_KEYS)
    }

    fn run<'a>(
        &self,
        node: &AstNode<'a>,
        ctx: &CheckCtx,
        semantic: &'a Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let AstKind::ObjectProperty(prop) = node.kind() else {
            return;
        };
        let Some(key) = prop.key.static_name() else {
            return;
        };
        if !WORKER_KEYS.contains(&key.as_ref()) || !is_config_file(ctx) {
            return;
        }
        if !is_in_project_entry(node, semantic) {
            return;
        }
        // Vitest 4 honours per-project worker limits.
        if ctx
            .project
            .nearest_dependency_version_min(ctx.path, "vitest")
            .is_some_and(|(major, _)| major >= 4)
        {
            return;
        }
        let (line, column) = byte_offset_to_line_col(ctx.source, prop.span.start as usize);
        diagnostics.push(Diagnostic {
            path: Arc::clone(&ctx.path_arc),
            line,
            column,
            rule_id: super::META.id.into(),
            message: format!(
                "Vitest before 4 ignores `{key}` in a project entry \u{2014} move it to the root config, or run the project as a separate Vitest invocation."
            ),
            severity: Severity::Error,
            span: None,
        });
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
        crate::rules::test_helpers::run_oxc_check(self, src, path, project, file)
    }
}
