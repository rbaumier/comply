//! no-hardcoded-ip Rust backend: the text backend's line scan, with IPs inside
//! test code (`#[cfg(test)]` modules, `#[test]` fns, `#![cfg(test)]` files)
//! skipped by resolving each candidate against the engine's tree.

use crate::diagnostic::Diagnostic;
use crate::rules::backend::{AstCheck, CheckCtx};
use crate::rules::rust_helpers::is_test_code;

#[derive(Debug)]
pub struct Check;

impl AstCheck for Check {
    fn check(&self, ctx: &CheckCtx, tree: &tree_sitter::Tree) -> Vec<Diagnostic> {
        super::text::scan(ctx, |ip_offset| {
            tree.root_node()
                .descendant_for_byte_range(ip_offset, ip_offset)
                .is_some_and(|node| is_test_code(node, ctx.source.as_bytes(), ctx))
        })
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
    ) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_ast_check(self, src, path, project, file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::test_helpers::{run_rule, run_rule_gated};

    fn run_rust(source: &str) -> Vec<Diagnostic> {
        run_rule(&Check, source, "src/value.rs")
    }

    /// Counts `no-hardcoded-ip` findings from a full engine pass, which proves
    /// the Rust backend is registered as a tree-sitter check fed the engine's tree.
    fn engine_findings(source: &str) -> usize {
        crate::engine::lint_in_memory(
            std::path::Path::new("src/net.rs"),
            crate::files::Language::Rust,
            source,
            crate::config::default_static_config(),
            None,
        )
        .iter()
        .filter(|d| d.rule_id.as_ref() == "no-hardcoded-ip")
        .count()
    }

    #[test]
    fn engine_flags_ip_in_production_const() {
        assert_eq!(engine_findings("const HOST: &str = \"10.1.2.3\";\n"), 1);
    }

    #[test]
    fn engine_skips_ip_in_cfg_test_module() {
        let src = "#[cfg(test)]\nmod tests {\n    const HOST: &str = \"10.1.2.3\";\n}\n";
        assert_eq!(engine_findings(src), 0);
    }

    #[test]
    fn engine_skips_ip_in_top_level_test_fn() {
        let src = "#[test]\nfn connects() {\n    let host = \"10.1.2.3\";\n}\n";
        assert_eq!(engine_findings(src), 0);
    }

    #[test]
    fn allows_ip_literals_in_test_files_issue_1270() {
        // Issue #1270: literal IPs in test code are fixtures (testing IP-field
        // parsing/handling), not deployment config. `skip_in_test_dir` gates the
        // rule off for test paths — exercise that gate via `run_rule_gated`.
        let src = r#"let host = IpAddr::from_str("192.168.1.1").unwrap();"#;
        assert!(run_rule_gated(&Check, src, "src/query/term_query/mod_test.rs").is_empty());
        assert!(run_rule_gated(&Check, src, "tests/ip_query.rs").is_empty());
    }

    #[test]
    fn flags_ip_literals_outside_test_files_issue_1270() {
        // Negative space: the same literal IP in production source still flags.
        let src = r#"let host = IpAddr::from_str("192.168.1.1").unwrap();"#;
        assert_eq!(run_rule_gated(&Check, src, "src/server.rs").len(), 1);
    }

    #[test]
    fn allows_ip_in_inline_cfg_test_module_issue_5004() {
        // Issue #5004 (rust-lang/log src/kv/value.rs): an IP fixture inside an
        // inline `#[cfg(test)] mod tests` within a `src/` file is test data,
        // not deployment config, and must not flag.
        let src = r#"
pub fn serve() {
    connect("10.0.0.5");
    connect("8.8.8.8");
}

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn test_net_to_value_display() {
        assert_eq!(
            std::net::Ipv4Addr::from_str("192.168.10.100").unwrap().to_string(),
            "192.168.10.100"
        );
        let host = "172.16.0.9";
    }
}
"#;
        let diags = run_rust(src);
        // Both quoted IPs inside `mod tests` are skipped; both quoted IPs in
        // `serve()` (production code) still flag.
        let ips: Vec<&str> = diags
            .iter()
            .map(|d| d.message.split('`').nth(1).unwrap())
            .collect();
        assert_eq!(ips, ["10.0.0.5", "8.8.8.8"], "production IPs only: {diags:?}");
    }

    #[test]
    fn flags_ip_in_cfg_not_test_module_issue_5004() {
        // Negative space: `#[cfg(not(test))]` is production-only, so an IP
        // inside it must still flag — the test-context skip must not over-match.
        let src = r#"
#[cfg(not(test))]
mod prod {
    fn endpoint() -> &'static str {
        "10.0.0.5"
    }
}
"#;
        assert_eq!(run_rust(src).len(), 1, "{:?}", run_rust(src));
    }
}
