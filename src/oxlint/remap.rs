//! Remap table: oxlint's reported diagnostic `code` → comply's RuleMeta.
//!
//! Oxlint reports `typescript(foo)` for config key `typescript/foo`.
//! An unmapped code keeps its raw id.
//! `[overrides]`, `comply-ignore` and post-filters then miss it.

use rustc_hash::FxHashMap;

use crate::diagnostic::Severity;
use crate::rules::meta::RuleMeta;

/// Build a lookup table from oxlint's reported `code` string to the comply
/// RuleMeta that owns it.
pub fn build_table(
    bindings: &[(&'static str, &'static RuleMeta, Severity)],
) -> FxHashMap<String, &'static RuleMeta> {
    let mut table = FxHashMap::with_capacity_and_hasher(bindings.len(), Default::default());
    for (key, meta, _) in bindings {
        table.insert(config_key_to_oxlint_code(key), *meta);
    }
    table
}

/// The code oxlint reports for a comply config key.
/// The format holds from `OXLINT_FLOOR` on:
/// - `nextjs/*` → `next(*)`.
/// - `react/exhaustive-deps` → `react-hooks(exhaustive-deps)`.
/// - any other `<plugin>/*` → `<plugin>(*)`.
/// - bare eslint core → `eslint(*)`.
pub fn config_key_to_oxlint_code(config_key: &str) -> String {
    // oxlint reports this `react/` rule under its `react-hooks` plugin.
    if config_key == "react/exhaustive-deps" {
        return "react-hooks(exhaustive-deps)".to_string();
    }
    if let Some(rest) = config_key.strip_prefix("nextjs/") {
        return format!("next({rest})");
    }
    match config_key.split_once('/') {
        Some((plugin, rest)) => format!("{plugin}({rest})"),
        None => format!("eslint({config_key})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Codes observed from oxlint 1.92 and 1.97 on the same config.
    #[test]
    fn config_key_transforms_match_oxlint_codes() {
        let cases = [
            (
                "typescript/no-floating-promises",
                "typescript(no-floating-promises)",
            ),
            ("import/no-default-export", "import(no-default-export)"),
            ("unicorn/no-array-for-each", "unicorn(no-array-for-each)"),
            ("promise/param-names", "promise(param-names)"),
            (
                "vue/no-import-compiler-macros",
                "vue(no-import-compiler-macros)",
            ),
            ("jest/no-export", "jest(no-export)"),
            (
                "nextjs/no-html-link-for-pages",
                "next(no-html-link-for-pages)",
            ),
            (
                "react/jsx-curly-brace-presence",
                "react(jsx-curly-brace-presence)",
            ),
            ("react/exhaustive-deps", "react-hooks(exhaustive-deps)"),
            ("oxc/no-barrel-file", "oxc(no-barrel-file)"),
            ("eqeqeq", "eslint(eqeqeq)"),
        ];
        for (key, code) in cases {
            assert_eq!(config_key_to_oxlint_code(key), code, "config key {key}");
        }
    }

    /// Each delegated prefix has a verified oxlint plugin name.
    /// `build_table` keeps the last of two keys sharing a code.
    #[test]
    fn every_registered_binding_maps_to_a_distinct_verified_code() {
        // A new prefix (`jsx-a11y/`, say) fails here.
        // Verify its reported name on a real oxlint run first.
        const VERIFIED_PREFIXES: [&str; 9] = [
            "typescript",
            "import",
            "unicorn",
            "promise",
            "vue",
            "nextjs",
            "react",
            "jest",
            "oxc",
        ];
        for bindings in [
            crate::rules::collect_oxlint_bindings(),
            crate::rules::collect_tsgolint_bindings(),
        ] {
            for (key, _, _) in &bindings {
                if let Some((prefix, _)) = key.split_once('/') {
                    assert!(
                        VERIFIED_PREFIXES.contains(&prefix),
                        "delegated key {key} uses an unverified oxlint plugin prefix"
                    );
                }
            }
            assert_eq!(
                build_table(&bindings).len(),
                bindings.len(),
                "two delegated keys map to the same oxlint code"
            );
        }
    }
}
