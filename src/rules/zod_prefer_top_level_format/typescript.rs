//! zod-prefer-top-level-format backend — flag `z.string().email()`,
//! `z.string().url()`, `z.string().uuid()`, `z.number().int()`.
//!
//! Why: Zod v4 exposes top-level format functions (`z.email()`, `z.url()`,
//! `z.uuid()`, `z.int()`, `z.iso.datetime()`) that are shorter, faster,
//! and tree-shakeable compared to the `.string().method()` chain.
//!
//! These helpers exist only in zod v4, so the suggestion fires only when the
//! nearest `package.json` proves zod resolves to v4+ (any dep section, falling
//! back to the manifest's own `version` when it is the zod package itself).
//! zod's own backward-compat sources are never flagged: files under a `/v3/`
//! path segment, and files in the `classic/` re-export layer of the zod package
//! itself, where the chained API is the one being maintained.

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::backend::{AstCheck, CheckCtx};
use crate::rules::zod_helpers::zod_is_v4_or_later;

const KINDS: &[&str] = &["call_expression"];

const STRING_CHAIN_METHODS: &[(&str, &str)] = &[
    ("email", "z.email()"),
    ("url", "z.url()"),
    ("uuid", "z.uuid()"),
    ("cuid", "z.cuid()"),
    ("ulid", "z.ulid()"),
    ("datetime", "z.iso.datetime()"),
    ("date", "z.iso.date()"),
    ("time", "z.iso.time()"),
    ("ip", "z.ipv4() or z.ipv6()"),
];

#[derive(Debug)]
pub struct Check;

impl AstCheck for Check {
    fn interested_kinds(&self) -> Option<&'static [&'static str]> {
        Some(KINDS)
    }

    /// A finding needs the inner callee text to equal `z.string` or
    /// `z.number`, so a file without either cannot produce one.
    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["z.string", "z.number"])
    }

    fn visit_node(
        &self,
        node: tree_sitter::Node,
        ctx: &CheckCtx,
        _state: Option<&mut dyn std::any::Any>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let source_bytes = ctx.source.as_bytes();
        let Some(function) = node.child_by_field_name("function") else {
            return;
        };
        if function.kind() != "member_expression" {
            return;
        }
        let Some(property) = function.child_by_field_name("property") else {
            return;
        };
        let Some(object) = function.child_by_field_name("object") else {
            return;
        };
        let Ok(method_name) = property.utf8_text(source_bytes) else {
            return;
        };
        let string_replacement = STRING_CHAIN_METHODS
            .iter()
            .find(|(m, _)| *m == method_name)
            .map(|(_, replacement)| *replacement)
            .filter(|_| is_z_string_call(object, source_bytes));
        let is_number_int = method_name == "int" && is_z_number_call(object, source_bytes);
        if string_replacement.is_none() && !is_number_int {
            return;
        }
        // The file gates below are per-file constants; they run after the
        // syntactic match so a call that cannot match never pays for them.
        // Top-level format helpers (`z.email()` etc.) only exist in zod v4.
        // Skip zod's own backward-compat sources, where the chained API is the
        // one being maintained, not a consumer choosing an inferior form.
        if path_has_v3_segment(ctx.path) || is_zod_classic_compat_source(ctx) {
            return;
        }
        // Only fire when the nearest package.json proves zod resolves to v4+.
        if !zod_is_v4_or_later(ctx) {
            return;
        }

        // Check z.string().<method>()
        if let Some(replacement) = string_replacement {
            let pos = node.start_position();
            diagnostics.push(Diagnostic {
                path: std::sync::Arc::clone(&ctx.path_arc),
                line: pos.row + 1,
                column: pos.column + 1,
                rule_id: "zod-prefer-top-level-format".into(),
                message: format!(
                    "`z.string().{method_name}()` — use `{replacement}` \
                     directly. Top-level format helpers are shorter, \
                     faster, and tree-shakeable."
                ),
                severity: Severity::Error,
                span: None,
            });
        }
        // Check z.number().int()
        if is_number_int {
            let pos = node.start_position();
            diagnostics.push(Diagnostic {
                path: std::sync::Arc::clone(&ctx.path_arc),
                line: pos.row + 1,
                column: pos.column + 1,
                rule_id: "zod-prefer-top-level-format".into(),
                message: "`z.number().int()` — use `z.int()` directly.".into(),
                severity: Severity::Error,
                span: None,
            });
        }
    }
}

fn is_z_string_call(node: tree_sitter::Node, source: &[u8]) -> bool {
    is_z_method_call(node, "string", source)
}

fn is_z_number_call(node: tree_sitter::Node, source: &[u8]) -> bool {
    is_z_method_call(node, "number", source)
}

fn is_z_method_call(node: tree_sitter::Node, method: &str, source: &[u8]) -> bool {
    if node.kind() != "call_expression" {
        return false;
    }
    let Some(function) = node.child_by_field_name("function") else {
        return false;
    };
    function
        .utf8_text(source)
        .is_ok_and(|t| t == format!("z.{method}"))
}

/// True when the file path contains a `/v3/` segment — zod ships its v3-compat
/// API under `packages/zod/src/v3/`, where the chained `.email()` form is the
/// correct one and must not be flagged.
fn path_has_v3_segment(path: &std::path::Path) -> bool {
    path.components()
        .any(|c| c.as_os_str().to_str() == Some("v3"))
}

/// True for a file inside zod's own `classic/` backward-compat layer — the
/// directory where zod re-exports the chained API so v3 users can upgrade. Such
/// files (e.g. `v4/classic/from-json-schema.ts`) maintain the chained form
/// deliberately; `z.number().int()` produces a `ZodNumber`, distinct from
/// `z.int()`'s `ZodInt`, so the suggested replacement is not type-equivalent.
///
/// Gated on the nearest manifest being the zod package itself (`name == "zod"`)
/// so a consumer's unrelated `classic/` directory is still nudged.
fn is_zod_classic_compat_source(ctx: &CheckCtx) -> bool {
    let in_classic_dir = ctx
        .path
        .components()
        .any(|c| c.as_os_str().to_str() == Some("classic"));
    if !in_classic_dir {
        return false;
    }
    ctx.project
        .nearest_package_json(ctx.path)
        .is_some_and(|pkg| pkg.name.as_deref() == Some("zod"))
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
    use crate::config::Config;
    use crate::files::{Language, SourceFile};
    use crate::project::ProjectCtx;
    use std::fs;
    use tempfile::TempDir;

    /// Run the rule against `source` written to `rel_path` inside a temp project
    /// whose `package.json` is `pkg_json` (or no manifest when `None`).
    fn run_in_project(pkg_json: Option<&str>, rel_path: &str, source: &str) -> Vec<Diagnostic> {
        let dir = TempDir::new().unwrap();
        if let Some(pkg) = pkg_json {
            fs::write(dir.path().join("package.json"), pkg).unwrap();
        }
        let src_path = dir.path().join(rel_path);
        fs::create_dir_all(src_path.parent().unwrap()).unwrap();
        fs::write(&src_path, source).unwrap();
        let src_path = fs::canonicalize(&src_path).unwrap();

        let source_file = SourceFile {
            path: src_path.clone(),
            language: Language::TypeScript,
        };
        let refs: Vec<&SourceFile> = vec![&source_file];
        let config = Config::default();
        let project = ProjectCtx::load(&refs, &config);

        // Build the real per-file context and honour the production gate so the
        // `skip_in_test_dir` exemption is exercised, not bypassed.
        let file = crate::rules::file_ctx::FileCtx::build(
            &src_path,
            source,
            Language::TypeScript,
            &project,
        );
        if !super::super::META.applies_to_file(&file) {
            return vec![];
        }

        crate::rules::test_helpers::run_rule_with_ctx(&Check, source, &src_path, &project, &file)
    }

    const V4_PKG: &str = r#"{"name":"app","version":"1.0.0","dependencies":{"zod":"^4.0.0"}}"#;

    #[test]
    fn flags_string_email_on_v4() {
        let d = run_in_project(Some(V4_PKG), "app.ts", "const s = z.string().email();");
        assert_eq!(d.len(), 1);
        assert!(d[0].message.contains("z.email()"));
    }

    #[test]
    fn flags_string_url_on_v4() {
        assert_eq!(
            run_in_project(Some(V4_PKG), "app.ts", "const s = z.string().url();").len(),
            1
        );
    }

    #[test]
    fn flags_number_int_on_v4() {
        assert_eq!(
            run_in_project(Some(V4_PKG), "app.ts", "const s = z.number().int();").len(),
            1
        );
    }

    #[test]
    fn allows_top_level_format_on_v4() {
        assert!(run_in_project(Some(V4_PKG), "app.ts", "const s = z.email();").is_empty());
        assert!(run_in_project(Some(V4_PKG), "app.ts", "const s = z.int();").is_empty());
    }

    #[test]
    fn allows_plain_string_schema_on_v4() {
        assert!(run_in_project(Some(V4_PKG), "app.ts", "const s = z.string();").is_empty());
    }

    #[test]
    fn silent_on_v3_project() {
        let pkg = r#"{"name":"app","version":"1.0.0","dependencies":{"zod":"^3"}}"#;
        assert!(run_in_project(Some(pkg), "app.ts", "const s = z.string().email();").is_empty());
    }

    #[test]
    fn silent_on_v3_or_v4_range() {
        let pkg = r#"{"name":"app","version":"1.0.0","dependencies":{"zod":"^3 || ^4"}}"#;
        assert!(run_in_project(Some(pkg), "app.ts", "const s = z.string().email();").is_empty());
    }

    #[test]
    fn silent_without_package_json() {
        assert!(run_in_project(None, "app.ts", "const s = z.string().email();").is_empty());
    }

    #[test]
    fn silent_when_zod_undeclared() {
        let pkg = r#"{"name":"app","version":"1.0.0","dependencies":{"react":"^18"}}"#;
        assert!(run_in_project(Some(pkg), "app.ts", "const s = z.string().email();").is_empty());
    }

    #[test]
    fn silent_on_undeterminable_version() {
        let pkg = r#"{"name":"app","version":"1.0.0","dependencies":{"zod":"latest"}}"#;
        assert!(run_in_project(Some(pkg), "app.ts", "const s = z.string().email();").is_empty());
    }

    #[test]
    fn fires_via_dev_dependencies() {
        let pkg = r#"{"name":"app","version":"1.0.0","devDependencies":{"zod":"4.1.0"}}"#;
        assert_eq!(
            run_in_project(Some(pkg), "app.ts", "const s = z.string().email();").len(),
            1
        );
    }

    #[test]
    fn fires_via_own_version_when_zod_package() {
        let pkg = r#"{"name":"zod","version":"4.0.5"}"#;
        assert_eq!(
            run_in_project(Some(pkg), "src/index.ts", "const s = z.string().email();").len(),
            1
        );
    }

    #[test]
    fn silent_on_v3_path_segment_inside_v4_package() {
        let pkg = r#"{"name":"zod","version":"4.0.5"}"#;
        assert!(
            run_in_project(Some(pkg), "src/v3/types.ts", "const s = z.string().email();")
                .is_empty()
        );
    }

    const ZOD_PKG: &str = r#"{"name":"zod","version":"4.0.5"}"#;

    // Issue #3369, context 1: zod's v4/classic backward-compat tests
    // intentionally exercise the chained API to verify it still works. The
    // central `skip_in_test_dir` gate (`/tests/` + `.test.` path) exempts them.
    #[test]
    fn silent_in_classic_compat_tests_issue3369() {
        assert!(
            run_in_project(
                Some(ZOD_PKG),
                "packages/zod/src/v4/classic/tests/string.test.ts",
                r#"const uuid = z.string().uuid("custom error");"#,
            )
            .is_empty()
        );
        assert!(
            run_in_project(
                Some(ZOD_PKG),
                "packages/zod/src/v4/classic/tests/template-literal.test.ts",
                r#"const email = z.templateLiteral(["", z.string().email()]);"#,
            )
            .is_empty()
        );
    }

    // Issue #3369, context 2: the zod package's own `classic/` compat-layer
    // source maintains the chained form deliberately (`z.number().int()` is a
    // `ZodNumber`, distinct from `z.int()`'s `ZodInt`); it is not a consumer to
    // nudge.
    #[test]
    fn silent_in_classic_compat_source_issue3369() {
        assert!(
            run_in_project(
                Some(ZOD_PKG),
                "packages/zod/src/v4/classic/from-json-schema.ts",
                "const numberSchema = z.number().int();",
            )
            .is_empty()
        );
    }

    // Over-exemption guard: a normal application file that happens to live under
    // a `classic/` directory is still nudged — the exemption is gated on the
    // manifest being the zod package itself.
    #[test]
    fn nudges_classic_dir_in_consumer_app() {
        assert_eq!(
            run_in_project(
                Some(V4_PKG),
                "src/classic/schema.ts",
                "const s = z.string().email();",
            )
            .len(),
            1
        );
    }

    /// Lint `source` through the engine at `app.ts` of a temp project whose
    /// manifest declares `zod` at `zod_range`.
    fn engine_run_with_zod(zod_range: &str, source: &str) -> Vec<Diagnostic> {
        let dir = TempDir::new().unwrap();
        let pkg = format!(
            r#"{{"name":"app","version":"1.0.0","dependencies":{{"zod":"{zod_range}"}}}}"#
        );
        fs::write(dir.path().join("package.json"), pkg).unwrap();
        crate::rules::test_helpers::engine_diagnostics_of(
            super::super::META.id,
            source,
            dir.path().join("app.ts"),
        )
    }

    #[test]
    fn fires_through_the_engine_on_v4() {
        let src = "const a = z.string().email();\nconst b = z.number().int();\n";
        assert_eq!(engine_run_with_zod("^4.0.0", src).len(), 2);
    }

    #[test]
    fn engine_stays_silent_on_v3_for_every_call() {
        let src = "const a = z.string().email();\nconst b = z.number().int();\n\
                   const c = z.string().url().min(1);\nconst d = z.object({ e: z.string().uuid() });\n";
        assert!(engine_run_with_zod("^3.22.0", src).is_empty());
    }
}
