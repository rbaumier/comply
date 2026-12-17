//! Cheap pre-pass that checks whether a source file mentions any of the
//! literal substrings a rule cares about.
//!
//! Rules opt in by overriding `prefilter()` on `AstCheck` / `TextCheck` /
//! `OxcCheck`, or `prefilter_ascii_case_insensitive()` on `AstCheck` for
//! keywords the rule matches case-insensitively (SQL). When either returns
//! `Some(&[...])`, the engine calls
//! [`source_matches_prefilter`] before invoking the rule's full traversal
//! and skips the rule entirely on files where none of the literals appear.

use memchr::memmem;

/// Pre-built searchers for a rule's prefilter literals: exact literals use
/// SIMD `memmem` finders, ASCII-case-insensitive ones a `memchr2` scan.
pub(super) struct PrefilterFinders {
    exact: Vec<memmem::Finder<'static>>,
    ascii_case_insensitive: &'static [&'static str],
}

/// Build the searchers once from a backend's static literal slices. `None`
/// when the backend declares neither list (the rule always runs).
pub(super) fn build_finders(
    exact: Option<&'static [&'static str]>,
    ascii_case_insensitive: Option<&'static [&'static str]>,
) -> Option<PrefilterFinders> {
    if exact.is_none() && ascii_case_insensitive.is_none() {
        return None;
    }
    Some(PrefilterFinders {
        exact: exact
            .unwrap_or_default()
            .iter()
            .map(|lit| memmem::Finder::new(lit.as_bytes()))
            .collect(),
        ascii_case_insensitive: ascii_case_insensitive.unwrap_or_default(),
    })
}

/// True if `source` contains at least one of the pre-built patterns.
#[inline]
pub(super) fn source_matches_prefilter(source: &str, finders: &PrefilterFinders) -> bool {
    let haystack = source.as_bytes();
    finders.exact.iter().any(|f| f.find(haystack).is_some())
        || finders
            .ascii_case_insensitive
            .iter()
            .any(|lit| contains_ascii_case_insensitive(haystack, lit.as_bytes()))
}

/// ASCII-case-insensitive substring search: `memchr2` on both cases of the
/// needle's first byte, then a case-folded compare of the window.
fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    memchr::memchr2_iter(
        first.to_ascii_lowercase(),
        first.to_ascii_uppercase(),
        haystack,
    )
    .any(|i| {
        haystack
            .get(i + 1..i + 1 + rest.len())
            .is_some_and(|window| window.eq_ignore_ascii_case(rest))
    })
}

#[cfg(test)]
mod tests {
    use super::{build_finders, source_matches_prefilter};

    fn finders(lits: &'static [&'static str]) -> super::PrefilterFinders {
        build_finders(Some(lits), None).unwrap()
    }

    #[test]
    fn empty_literals_returns_false() {
        assert!(!source_matches_prefilter("anything", &finders(&[])));
    }

    #[test]
    fn single_literal_present() {
        assert!(source_matches_prefilter("x foo y", &finders(&["foo"])));
    }

    #[test]
    fn single_literal_absent() {
        assert!(!source_matches_prefilter("bar", &finders(&["foo"])));
    }

    #[test]
    fn multiple_literals_any_match() {
        assert!(source_matches_prefilter(
            "...bar...",
            &finders(&["foo", "bar"])
        ));
    }

    #[test]
    fn multiple_literals_none_match() {
        assert!(!source_matches_prefilter("baz", &finders(&["foo", "bar"])));
    }

    #[test]
    fn case_sensitive() {
        assert!(!source_matches_prefilter("foo", &finders(&["Foo"])));
    }

    fn ascii_ci_finders(lits: &'static [&'static str]) -> super::PrefilterFinders {
        build_finders(None, Some(lits)).unwrap()
    }

    #[test]
    fn no_literal_list_means_no_prefilter() {
        assert!(build_finders(None, None).is_none());
    }

    #[test]
    fn ascii_case_insensitive_literal_matches_any_case() {
        assert!(source_matches_prefilter(
            "alter table t Drop CoLuMn x",
            &ascii_ci_finders(&["drop column"])
        ));
    }

    #[test]
    fn ascii_case_insensitive_literal_absent() {
        let finders = ascii_ci_finders(&["drop column"]);
        assert!(!source_matches_prefilter("drop_column", &finders));
        assert!(!source_matches_prefilter("dropcolumn", &finders));
        assert!(!source_matches_prefilter("drop colum", &finders));
    }

    #[test]
    fn ascii_case_insensitive_needle_at_end_of_haystack() {
        assert!(source_matches_prefilter(
            "x DROP COLUMN",
            &ascii_ci_finders(&["drop column"])
        ));
    }

    #[test]
    fn ascii_case_insensitive_non_letter_first_byte() {
        let finders = ascii_ci_finders(&["_id"]);
        assert!(source_matches_prefilter("user_ID", &finders));
        assert!(!source_matches_prefilter("user-id", &finders));
    }

    #[test]
    fn exact_and_ascii_case_insensitive_lists_are_a_union() {
        let finders = build_finders(Some(&["Foo"]), Some(&["bar"])).unwrap();
        assert!(source_matches_prefilter("Foo", &finders));
        assert!(source_matches_prefilter("BAR", &finders));
        assert!(!source_matches_prefilter("foo", &finders));
    }
}

#[cfg(test)]
mod prefilter_is_file_scoped_tests {
    use crate::config::default_static_config;
    use crate::engine::lint_in_memory;
    use crate::files::Language;
    use std::path::Path;

    /// Issue #8507: a prefilter reads the file, not the node.
    /// `rust-secret-type-derives-debug` visits `struct_item`, prefiltered on `derive`.
    /// Tree-sitter puts `derive` in the sibling `attribute_item`.
    #[test]
    fn rule_fires_when_its_literal_lives_in_a_sibling_node() {
        let source = "#[derive(Debug)]\npub struct ApiKey(String);\n";
        let diagnostics = lint_in_memory(
            Path::new("src/auth.rs"),
            Language::Rust,
            source,
            default_static_config(),
            None,
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d.rule_id.as_ref() == "rust-secret-type-derives-debug"),
            "expected the derived `Debug` to be flagged, got: {diagnostics:?}",
        );
    }

    fn fires_drop_column_rule(source: &str) -> bool {
        lint_in_memory(
            Path::new("src/migrate.rs"),
            Language::Rust,
            source,
            default_static_config(),
            None,
        )
        .iter()
        .any(|d| d.rule_id.as_ref() == "sql-no-drop-column-without-expand")
    }

    /// `sql-no-drop-column-without-expand` declares an ASCII-case-insensitive
    /// prefilter: a lowercase SQL literal still reaches the rule.
    #[test]
    fn ascii_case_insensitive_prefilter_lets_lowercase_sql_through() {
        assert!(fires_drop_column_rule(
            "fn f() { let m = \"alter table account drop column legacy_flag;\"; }\n"
        ));
    }

    #[test]
    fn ascii_case_insensitive_prefilter_skips_file_without_literal() {
        assert!(!fires_drop_column_rule(
            "fn f() { let m = \"ALTER TABLE account ADD COLUMN flag bool;\"; }\n"
        ));
    }
}

#[cfg(test)]
mod lint_in_memory_prefilter_tests {
    use crate::config::default_static_config;
    use crate::engine::lint_in_memory;
    use crate::files::Language;
    use std::path::Path;

    /// `no-eval` declares `prefilter = ["eval"]`. A TypeScript source that
    /// never mentions `eval` must produce zero diagnostics for that rule
    /// even when run through the LSP path.
    #[test]
    fn lint_in_memory_skips_rule_when_prefilter_literal_absent() {
        let source = "const x = 1;\nconst y = x + 2;\n";
        let diagnostics = lint_in_memory(
            Path::new("scratch.ts"),
            Language::TypeScript,
            source,
            default_static_config(),
            None,
        );
        assert!(
            diagnostics.iter().all(|d| d.rule_id.as_ref() != "no-eval"),
            "expected zero `no-eval` diagnostics on prefilter-miss source, got: {diagnostics:?}",
        );
    }

    /// Sanity check: when the literal IS present and the call is real,
    /// the rule still fires through `lint_in_memory`. Guards against the
    /// prefilter accidentally short-circuiting valid hits.
    #[test]
    fn lint_in_memory_runs_rule_when_prefilter_literal_present() {
        let source = "const r = eval(\"1 + 2\");\n";
        let diagnostics = lint_in_memory(
            Path::new("scratch.ts"),
            Language::TypeScript,
            source,
            default_static_config(),
            None,
        );
        assert!(
            diagnostics.iter().any(|d| d.rule_id.as_ref() == "no-eval"),
            "expected at least one `no-eval` diagnostic when source contains eval(), got: {diagnostics:?}",
        );
    }

    fn fires_no_type_assertion(path: &str, source: &str) -> bool {
        lint_in_memory(
            Path::new(path),
            Language::TypeScript,
            source,
            default_static_config(),
            None,
        )
        .iter()
        .any(|d| d.rule_id.as_ref() == "no-type-assertion")
    }

    /// Issue #1284: a file whose header is a TanStack-style codegen banner is
    /// machine-generated and must be exempt from every rule, even when its name
    /// and directory carry no codegen signal.
    #[test]
    fn generated_header_exempts_all_rules_issue1284() {
        let body = "const x = foo as string;\n";
        // Baseline: the same body in a hand-written file still fires.
        assert!(
            fires_no_type_assertion("src/schema.ts", body),
            "no-type-assertion should fire on a plain hand-written file"
        );
        // TanStack Router header → exempt.
        let tanstack = format!(
            "/* eslint-disable */\n\n// @ts-nocheck\n\n// This file was automatically generated by TanStack Router.\n{body}"
        );
        assert!(
            !fires_no_type_assertion("src/schema.ts", &tanstack),
            "a TanStack-style generated header must exempt the file from all rules"
        );
    }

    /// A `*.gen.ts`-named file is generated by naming convention alone.
    #[test]
    fn gen_named_file_exempts_all_rules_issue1284() {
        let body = "const x = foo as string;\n";
        assert!(
            !fires_no_type_assertion("src/routeTree.gen.ts", body),
            "a *.gen.ts file must be exempt from all rules"
        );
    }

    /// Negative space: a scoped `eslint-disable-next-line` in a hand-written
    /// file must NOT exempt the whole file.
    #[test]
    fn scoped_eslint_disable_does_not_exempt_file_issue1284() {
        let source = "// eslint-disable-next-line some-rule\nconst x = foo as string;\n";
        assert!(
            fires_no_type_assertion("src/schema.ts", source),
            "a scoped eslint-disable-next-line must not exempt the whole file"
        );
    }
}
