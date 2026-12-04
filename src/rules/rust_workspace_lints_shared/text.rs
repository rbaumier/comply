//! Two complementary checks keyed off whether the manifest looks like
//! a workspace root or a member crate:
//!
//! - **Root manifest** (contains `[workspace]`): must also contain a
//!   `[workspace.lints` section header (e.g. `[workspace.lints.clippy]`).
//! - **Member manifest** (has `[package]` but no `[workspace]`): must
//!   contain a `[lints]` section with `workspace = true`.
//!   A workspace root must also sit above it.
//!
//! Both diagnostics anchor on line 1 because the absence of a section
//! has no meaningful line number.

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::backend::{CheckCtx, TextCheck};
use crate::rules::rust_helpers::{has_workspace_above, is_workspace_manifest};

#[derive(Debug)]
pub struct Check;

impl TextCheck for Check {
    fn check(&self, ctx: &CheckCtx) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();
        if ctx.path.file_name().is_none_or(|n| n != "Cargo.toml") {
            return diagnostics;
        }

        let has_workspace = is_workspace_manifest(ctx.source);
        let has_package = ctx
            .source
            .lines()
            .any(|l| l.trim_start().starts_with("[package]"));
        let has_workspace_lints = ctx
            .source
            .lines()
            .any(|l| l.trim_start().starts_with("[workspace.lints"));

        if has_workspace && !has_workspace_lints {
            diagnostics.push(Diagnostic {
                path: std::sync::Arc::clone(&ctx.path_arc),
                line: 1,
                column: 1,
                rule_id: super::META.id.into(),
                message: "workspace root is missing `[workspace.lints.*]` — \
                          declare a shared lint policy (clippy/rust/rustdoc) \
                          so member crates can inherit it."
                    .into(),
                severity: Severity::Error,
                span: None,
            });
        }

        // Member crate check: has [package] but no [workspace]. It must
        // declare `[lints]` followed by `workspace = true`.
        // Outside a workspace, a crate has no lints to inherit.
        let is_member = !has_workspace && has_workspace_above(ctx.path);
        if has_package && is_member {
            let mut in_lints = false;
            let mut inherits = false;
            for line in ctx.source.lines() {
                let trimmed = line.trim_start();
                if trimmed.starts_with('[') {
                    in_lints = trimmed.starts_with("[lints]");
                    continue;
                }
                if in_lints && trimmed.replace(' ', "").starts_with("workspace=true") {
                    inherits = true;
                    break;
                }
            }
            if !inherits {
                diagnostics.push(Diagnostic {
                    path: std::sync::Arc::clone(&ctx.path_arc),
                    line: 1,
                    column: 1,
                    rule_id: super::META.id.into(),
                    message: "member crate does not inherit workspace lints — \
                              add `[lints]` and `workspace = true` to share the \
                              workspace's lint policy."
                        .into(),
                    severity: Severity::Error,
                    span: None,
                });
            }
        }

        diagnostics
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::test_helpers::run_manifest_check;

    #[test]
    fn flags_workspace_without_shared_lints() {
        let src = "[workspace]\nmembers = [\"a\"]\n";
        assert_eq!(run_manifest_check(&Check, src, true).len(), 1);
    }

    #[test]
    fn flags_member_crate_missing_lints_inherit() {
        let src = "[package]\nname = \"foo\"\nversion = \"0.1.0\"\n";
        assert_eq!(run_manifest_check(&Check, src, true).len(), 1);
    }

    #[test]
    fn allows_workspace_with_shared_lints() {
        let src = "[workspace]\nmembers = [\"a\"]\n\n[workspace.lints.clippy]\nall = \"warn\"\n";
        assert!(run_manifest_check(&Check, src, true).is_empty());
    }

    #[test]
    fn allows_member_that_inherits_lints() {
        let src = "[package]\nname = \"foo\"\n\n[lints]\nworkspace = true\n";
        assert!(run_manifest_check(&Check, src, true).is_empty());
    }

    // Outside any workspace, no lint policy exists to inherit.
    // cargo refuses `[lints] workspace = true` there.
    #[test]
    fn skips_a_crate_outside_any_workspace() {
        let src = "[package]\nname = \"foo\"\nversion = \"0.1.0\"\n";
        assert!(run_manifest_check(&Check, src, false).is_empty());
        assert_eq!(run_manifest_check(&Check, src, true).len(), 1);
    }
}
