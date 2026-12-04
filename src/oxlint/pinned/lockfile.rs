//! The oxlint and typescript-go versions a project's lockfiles name.
//! A lockfile only picks among the releases comply pins.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::output::path_line;
use crate::toolchain::ToolchainError;

/// The lockfiles comply reads, in a project root.
const LOCKFILES: [&str; 5] = [
    "npm-shrinkwrap.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
];

/// The packages whose versions pick a release.
const PACKAGES: [&str; 3] = ["oxlint", "oxlint-tsgolint", "@typescript/native-preview"];

/// How deep npm's old `dependencies` tree is read.
const NPM_DEPTH: usize = 64;

/// One version a lockfile names.
pub(super) struct Named {
    pub(super) file: PathBuf,
    pub(super) package: &'static str,
    pub(super) version: String,
}

/// Every version of `PACKAGES` the lockfiles in `root` name.
/// A lockfile comply cannot read or parse is refused.
pub(super) fn named(root: &Path) -> Result<Vec<Named>, ToolchainError> {
    let mut found = Vec::new();
    for name in LOCKFILES {
        let file = root.join(name);
        let text = match crate::index_view::read_to_string(&file) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(refused(&file, &err.to_string())),
        };
        let pairs = match name {
            "pnpm-lock.yaml" => Some(pnpm(&text)),
            "yarn.lock" => Some(yarn(&text)),
            "bun.lock" => bun(&text),
            _ => npm(&text),
        };
        let pairs = pairs.ok_or_else(|| refused(&file, "it does not parse"))?;
        for (package, version) in pairs {
            if let Some(package) = PACKAGES.iter().find(|known| **known == package) {
                found.push(Named {
                    file: file.clone(),
                    package,
                    version,
                });
            }
        }
    }
    Ok(found)
}

/// Refuses the lockfile at `file`.
fn refused(file: &Path, why: &str) -> ToolchainError {
    ToolchainError::Unusable {
        what: format!(
            "comply could not read {}, which picks the oxlint it runs: {why}",
            path_line(file)
        ),
    }
}

/// The `(name, version)` pairs of an npm lockfile.
fn npm(text: &str) -> Option<Vec<(String, String)>> {
    let lock: Value = serde_json::from_str(text).ok()?;
    let mut pairs = Vec::new();
    let packages = lock.get("packages").and_then(Value::as_object);
    for (key, entry) in packages.into_iter().flatten() {
        let name = key.rsplit_once("node_modules/").map(|(_, name)| name);
        let version = entry.get("version").and_then(Value::as_str);
        if let (Some(name), Some(version)) = (name, version) {
            pairs.push((name.to_owned(), version.to_owned()));
        }
    }
    if let Some(dependencies) = lock.get("dependencies") {
        npm_tree(dependencies, 0, &mut pairs);
    }
    Some(pairs)
}

/// The pairs of npm's old nested `dependencies`.
fn npm_tree(dependencies: &Value, depth: usize, pairs: &mut Vec<(String, String)>) {
    let Some(dependencies) = dependencies.as_object() else {
        return;
    };
    if depth >= NPM_DEPTH {
        return;
    }
    for (name, entry) in dependencies {
        if let Some(version) = entry.get("version").and_then(Value::as_str) {
            pairs.push((name.clone(), version.to_owned()));
        }
        if let Some(nested) = entry.get("dependencies") {
            npm_tree(nested, depth.saturating_add(1), pairs);
        }
    }
}

/// The pairs of a pnpm lockfile's `packages` keys.
fn pnpm(text: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut is_packages = false;
    for line in text.lines() {
        if !line.starts_with(' ') && !line.trim().is_empty() {
            is_packages = line.trim_end() == "packages:";
        }
        let is_key = is_packages && line.starts_with("  ") && !line.starts_with("   ");
        let key = line.trim().strip_suffix(':').filter(|_| is_key);
        pairs.extend(key.and_then(pnpm_pair));
    }
    pairs
}

/// The pair of one pnpm `packages` key.
/// `/oxlint@1.90.0`, `oxlint@1.90.0(peer@1)` and `/oxlint/1.90.0` alike.
fn pnpm_pair(key: &str) -> Option<(String, String)> {
    let key = key.trim_matches(['\'', '"']).trim_start_matches('/');
    let key = key.split('(').next().unwrap_or(key);
    // Old keys read `name/version_peers`; newer ones `name@version`.
    let old = key.rsplit_once('/');
    let old = old.filter(|(_, version)| version.starts_with(|c: char| c.is_ascii_digit()));
    let (name, version) = old.or_else(|| split_spec(key))?;
    let version = version.split('_').next().unwrap_or(version);
    Some((name.to_owned(), version.to_owned()))
}

/// The pairs of a yarn lockfile, classic or berry.
fn yarn(text: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for line in text.lines() {
        if !line.starts_with(' ') {
            names = yarn_names(line);
        } else if let Some(version) = yarn_version(line) {
            pairs.extend(names.iter().map(|name| (name.clone(), version.to_owned())));
        }
    }
    pairs
}

/// The packages an unindented yarn line opens an entry for.
fn yarn_names(line: &str) -> Vec<String> {
    let specs = line.trim_end().strip_suffix(':').unwrap_or_default();
    let mut names: Vec<String> = Vec::new();
    for spec in specs.split(", ") {
        let name = split_spec(spec.trim_matches('"')).map(|(name, _)| name);
        if let Some(name) = name.filter(|name| !names.iter().any(|known| known == name)) {
            names.push(name.to_owned());
        }
    }
    names
}

/// The version an indented yarn line states, if it does.
fn yarn_version(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix("version")?;
    let rest = rest.strip_prefix(':').or_else(|| rest.strip_prefix(' '))?;
    Some(rest.trim().trim_matches('"'))
}

/// The pairs of a bun text lockfile.
fn bun(text: &str) -> Option<Vec<(String, String)>> {
    let lock = crate::project::parse_jsonc(text)?;
    let packages = lock.get("packages").and_then(Value::as_object);
    let specs = packages
        .into_iter()
        .flatten()
        .filter_map(|(_, entry)| entry.get(0)?.as_str());
    let pairs = specs
        .filter_map(split_spec)
        .map(|(name, version)| (name.to_owned(), version.to_owned()));
    Some(pairs.collect())
}

/// `name@version` split at the `@` after a scope's.
fn split_spec(spec: &str) -> Option<(&str, &str)> {
    let (at, _) = spec.char_indices().skip(1).find(|(_, c)| *c == '@')?;
    Some((spec.get(..at)?, spec.get(at.saturating_add(1)..)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The oxlint pairs of `pairs`.
    fn oxlint(pairs: Vec<(String, String)>) -> Vec<String> {
        let named = pairs.into_iter().filter(|(name, _)| name == "oxlint");
        named.map(|(_, version)| version).collect()
    }

    #[test]
    fn a_scoped_spec_splits_after_its_scope() {
        assert_eq!(split_spec("@a/b@1.0.0"), Some(("@a/b", "1.0.0")));
        assert_eq!(split_spec("oxlint@^1.90.0"), Some(("oxlint", "^1.90.0")));
        assert_eq!(split_spec("oxlint"), None);
    }

    #[test]
    fn npm_lockfiles_name_versions_in_both_layouts() {
        let current = r#"{"packages": {"": {}, "node_modules/oxlint": {"version": "1.90.0"}}}"#;
        assert_eq!(oxlint(npm(current).unwrap()), ["1.90.0"]);
        let old = r#"{"dependencies": {"a": {"version": "1.0.0",
            "dependencies": {"oxlint": {"version": "1.58.0"}}}}}"#;
        assert_eq!(oxlint(npm(old).unwrap()), ["1.58.0"]);
        assert!(npm("{").is_none());
    }

    #[test]
    fn pnpm_keys_name_versions_in_each_format() {
        let lock = "lockfileVersion: '9.0'\nimporters:\n  .:\n    devDependencies:\n      \
                    oxlint:\npackages:\n  oxlint@1.90.0:\n    resolution: {}\n  \
                    '/oxlint@1.58.0(oxlint-tsgolint@7.0.2005)':\n    resolution: {}\n  \
                    /oxlint/1.0.0_x@1:\n    resolution: {}\nsnapshots:\n  oxlint@9.9.9:\n";
        assert_eq!(oxlint(pnpm(lock)), ["1.90.0", "1.58.0", "1.0.0"]);
    }

    #[test]
    fn yarn_entries_name_their_resolved_version() {
        let classic = "\"oxlint@^1.58.0\", oxlint@~1.58:\n  version \"1.58.0\"\n";
        assert_eq!(oxlint(yarn(classic)), ["1.58.0"]);
        let berry = "\"oxlint@npm:^1.90.0\":\n  version: 1.90.0\n  resolution: x\n";
        assert_eq!(oxlint(yarn(berry)), ["1.90.0"]);
    }

    #[test]
    fn bun_entries_name_their_version() {
        let lock = "{\n  // a comment\n  \"packages\": {\n    \"oxlint\": \
                    [\"oxlint@1.58.0\", \"\", {}, \"sha512-x\"],\n  },\n}\n";
        assert_eq!(oxlint(bun(lock).unwrap()), ["1.58.0"]);
    }
}
