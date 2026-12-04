//! The config files comply knows, and what each one does.
//! One table holds every name, so no list drifts.
//! Names match whatever their case, as on a macOS disk.

use std::path::Path;

/// What a config does for comply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// Any change to it changes the lint policy.
    WholePolicy,
    /// Some of its sections set the lint policy.
    SectionedPolicy,
    /// comply reads it from the index in a staged run.
    ReadByComply,
    /// An external linter reads it above a judged file.
    ReadByTool,
    /// comply reads it to decide what it lints.
    Decisive,
}

/// How a table row matches a path, in lowercase.
#[derive(Debug, Clone, Copy)]
enum Pattern {
    /// The whole file name.
    Name(&'static str),
    /// A file name prefix, whatever follows.
    Prefix(&'static str),
    /// A file name suffix, whatever comes before.
    Suffix(&'static str),
    /// A file name prefix, then `.json` or `.jsonc`.
    JsonPrefix(&'static str),
    /// A file name inside a `.cargo` directory.
    CargoConfig(&'static str),
}

impl Pattern {
    /// Whether the row matches `path`.
    fn matches(self, path: &Path) -> bool {
        let name = lowercase_name(path);
        match self {
            Pattern::Name(whole) => name == whole,
            Pattern::Prefix(prefix) => name.starts_with(prefix),
            Pattern::Suffix(suffix) => name.ends_with(suffix),
            Pattern::JsonPrefix(prefix) => {
                let is_json = name.ends_with(".json") || name.ends_with(".jsonc");
                name.starts_with(prefix) && is_json
            }
            Pattern::CargoConfig(whole) => {
                let is_in_cargo_dir = path
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|dir| dir.eq_ignore_ascii_case(".cargo"));
                is_in_cargo_dir && name == whole
            }
        }
    }
}

/// The file name of `path`, in lowercase.
pub(crate) fn lowercase_name(path: &Path) -> String {
    path.file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase()
}

use Pattern::{CargoConfig, JsonPrefix, Name, Prefix, Suffix};
use Role::{Decisive, ReadByComply, ReadByTool, SectionedPolicy, WholePolicy};

/// Comply's own configs and ignore files.
const OWN: &[Role] = &[WholePolicy, ReadByComply, Decisive];

/// Configs both comply and an external linter read.
const SHARED: &[Role] = &[WholePolicy, ReadByComply, ReadByTool, Decisive];

/// Configs only an external linter reads.
const TOOL_ONLY: &[Role] = &[WholePolicy, ReadByTool, Decisive];

/// Files comply reads to decide, which set no lint policy.
const DECIDES: &[Role] = &[Decisive];

/// Every config comply knows, with its roles.
/// A path takes the roles of every row it matches.
const TABLE: &[(Pattern, &[Role])] = &[
    (Name("comply.toml"), OWN),
    (Name(".complyignore"), OWN),
    (Name(".gitignore"), OWN),
    (Name(".ignore"), OWN),
    (Name(".eslint-ignore"), OWN),
    (Prefix("eslint.config."), OWN),
    (Prefix(".eslintrc"), OWN),
    (Name(".eslintignore"), SHARED),
    (Name("clippy.toml"), SHARED),
    (Name(".clippy.toml"), SHARED),
    (Name("rust-toolchain"), SHARED),
    (Name("rust-toolchain.toml"), SHARED),
    (CargoConfig("config"), SHARED),
    (CargoConfig("config.toml"), SHARED),
    (Prefix(".oxlintrc"), TOOL_ONLY),
    (Prefix("oxlint.config."), TOOL_ONLY),
    (
        Name("package.json"),
        &[SectionedPolicy, ReadByComply, ReadByTool, Decisive],
    ),
    (Name("cargo.toml"), &[SectionedPolicy, Decisive, ReadByTool]),
    (
        JsonPrefix("tsconfig"),
        &[SectionedPolicy, ReadByTool, Decisive],
    ),
    (
        JsonPrefix("jsconfig"),
        &[SectionedPolicy, ReadByTool, Decisive],
    ),
    (Prefix("tsconfig"), DECIDES),
    (Prefix("jsconfig"), DECIDES),
    (Suffix(".d.ts"), DECIDES),
    (Suffix(".d.mts"), DECIDES),
    (Suffix(".d.cts"), DECIDES),
    (Suffix(".d.tsx"), DECIDES),
    (Name("pnpm-workspace.yaml"), DECIDES),
    (Name("deno.json"), DECIDES),
    (Name("deno.jsonc"), DECIDES),
    (Name("book.toml"), DECIDES),
    (Name("schema.prisma"), DECIDES),
    (Name(".env.example"), DECIDES),
    (Name("wrangler.toml"), DECIDES),
    (Name("wrangler.json"), DECIDES),
    (Name("wrangler.jsonc"), DECIDES),
    (Name(".dev.vars"), DECIDES),
    (Name("_routes.json"), DECIDES),
    (Name("partykit.json"), DECIDES),
    (Name("registry.json"), DECIDES),
    (Name("ng-package.json"), DECIDES),
    (Name("build.bazel"), DECIDES),
    (Name("index.html"), DECIDES),
    (Prefix(".babelrc"), DECIDES),
    (Prefix("babel.config"), DECIDES),
    (Prefix("vite.config"), DECIDES),
    (Prefix("vitest.config"), DECIDES),
    (Prefix("nuxt.config"), DECIDES),
    (Prefix("next.config"), DECIDES),
    (Prefix("react-router.config"), DECIDES),
    (Prefix("tailwind.config"), DECIDES),
    (Prefix("jest.config"), DECIDES),
    (Prefix("playwright.config"), DECIDES),
    (Prefix("metro.config"), DECIDES),
    (Prefix("webpack.config"), DECIDES),
    (Prefix("rsbuild.config"), DECIDES),
    (Prefix("rspack.config"), DECIDES),
    (Prefix("karma.conf"), DECIDES),
];

/// Whether the config at `path` plays `role`.
pub(crate) fn has_role(path: &Path, role: Role) -> bool {
    TABLE
        .iter()
        .any(|(pattern, roles)| roles.contains(&role) && pattern.matches(path))
}

/// Whether any change to `path` can change the lint policy.
pub(crate) fn is_policy(path: &Path) -> bool {
    has_role(path, WholePolicy) || has_role(path, SectionedPolicy)
}

/// Whether `path` is a TypeScript or JavaScript project config.
pub(crate) fn is_tsconfig(path: &Path) -> bool {
    JsonPrefix("tsconfig").matches(path) || JsonPrefix("jsconfig").matches(path)
}

/// Whether `path` is a `.gitignore` or an `.ignore`.
/// Only what it ignores sets the policy.
pub(crate) fn is_ignore_file(path: &Path) -> bool {
    Name(".gitignore").matches(path) || Name(".ignore").matches(path)
}

/// Whether `path` is a declaration file, whatever its case.
/// Read for types, never linted: the table's suffix rows.
pub(crate) fn is_declaration(path: &Path) -> bool {
    TABLE
        .iter()
        .any(|(pattern, _)| matches!(pattern, Suffix(_)) && pattern.matches(path))
}

/// Whether `path` is a cargo config, in a `.cargo` directory.
pub(crate) fn is_cargo_config(path: &Path) -> bool {
    CargoConfig("config").matches(path) || CargoConfig("config.toml").matches(path)
}

/// The files a cargo config includes, as named.
/// Recent cargo refuses a string or a name without `.toml`.
/// An older nightly may take both; comply reads them.
pub(crate) fn cargo_includes(config: &toml::Table) -> Vec<&str> {
    match config.get("include") {
        Some(toml::Value::String(name)) => vec![name.as_str()],
        Some(toml::Value::Array(entries)) => entries
            .iter()
            .filter_map(|entry| match entry {
                toml::Value::String(name) => Some(name.as_str()),
                toml::Value::Table(table) => table.get("path").and_then(toml::Value::as_str),
                // Cargo refuses any other shape.
                _ => None,
            })
            .collect(),
        // No include, or a shape cargo refuses.
        _ => Vec::new(),
    }
}

/// Whether `path` is an ESLint or oxlint data config.
pub(crate) fn is_lint_data(path: &Path) -> bool {
    Prefix(".eslintrc").matches(path) || Prefix(".oxlintrc").matches(path)
}

/// Whether `path` names a manifest of `name`, whatever its case.
pub(crate) fn is_named(path: &Path, name: &str) -> bool {
    lowercase_name(path) == name.to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Whatever comply or a linter reads must decide.
    // A policy file is wholly or partly policy, never both.
    #[test]
    fn every_role_implies_a_decisive_file() {
        for (pattern, roles) in TABLE {
            let is_read = [WholePolicy, SectionedPolicy, ReadByComply, ReadByTool]
                .iter()
                .any(|role| roles.contains(role));
            assert!(!is_read || roles.contains(&Decisive), "{pattern:?}");
            let is_both = roles.contains(&WholePolicy) && roles.contains(&SectionedPolicy);
            assert!(!is_both, "{pattern:?}");
        }
    }

    // A pattern in capitals would never match a lowercased name.
    #[test]
    fn every_pattern_is_lowercase() {
        for (pattern, _) in TABLE {
            let (Name(text) | Prefix(text) | Suffix(text) | JsonPrefix(text) | CargoConfig(text)) =
                *pattern;
            assert_eq!(text, text.to_ascii_lowercase(), "{pattern:?}");
        }
    }

    #[test]
    fn names_take_the_roles_of_their_rows() {
        let cases = [
            ("comply.toml", WholePolicy, true),
            ("a/.eslintrc.json", WholePolicy, true),
            ("tools/.cargo/config", WholePolicy, true),
            ("tools/.Cargo/Config.toml", WholePolicy, true),
            ("config.toml", WholePolicy, false),
            ("web/tsconfig.app.json", SectionedPolicy, true),
            ("web/TSConfig.json", SectionedPolicy, true),
            ("Rust-Toolchain.toml", ReadByTool, true),
            ("tsconfig.tsbuildinfo", SectionedPolicy, false),
            ("tsconfig.tsbuildinfo", Decisive, true),
            ("types/env.D.TS", Decisive, true),
            (".oxlintrc.json", ReadByComply, false),
            (".oxlintrc.json", ReadByTool, true),
            ("Cargo.toml", ReadByTool, true),
            ("CARGO.TOML", SectionedPolicy, true),
            ("src/lib.rs", Decisive, false),
        ];
        for (path, role, expected) in cases {
            assert_eq!(has_role(Path::new(path), role), expected, "{path} {role:?}");
        }
        for (path, expected) in [("a.D.MTS", true), ("b.d.tsx", true), ("c.ts", false)] {
            assert_eq!(is_declaration(Path::new(path)), expected, "{path}");
        }
    }
}
