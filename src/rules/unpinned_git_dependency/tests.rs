use std::path::Path;

use super::text::Check;
use crate::rules::backend::{CheckCtx, TextCheck};

fn flagged_lines(src: &str, path: &str) -> Vec<usize> {
    let diagnostics = Check.check(&CheckCtx::for_test(Path::new(path), src));
    assert!(
        diagnostics
            .iter()
            .all(|d| d.rule_id == "unpinned-git-dependency"),
        "{diagnostics:?}"
    );
    diagnostics.iter().map(|d| d.line).collect()
}

#[test]
fn cargo_unpinned_git_dependency_is_flagged_in_every_table() {
    let src = r#"[package]
name = "x"

[dependencies]
a = { git = "https://x/a" }
b = { git = "https://x/b", branch = "main" }

[dependencies.c]
git = "https://x/c"

[dev-dependencies]
d = { git = "https://x/d" }

[build-dependencies]
e = { git = "https://x/e" }

[target.'cfg(unix)'.dependencies]
f = { git = "https://x/f" }

[workspace.dependencies]
g = { git = "https://x/g" }
"#;
    assert_eq!(flagged_lines(src, "Cargo.toml"), [5, 6, 8, 12, 15, 18, 21]);
}

#[test]
fn cargo_pinned_registry_and_path_dependencies_are_silent() {
    let src = r#"[dependencies]
a = { git = "https://x/a", rev = "abc123" }
b = "1.0"
c = { version = "1" }
d = { path = "../x" }
e = { workspace = true }

[dependencies.f]
git = "https://x/f"
tag = "v1"
"#;
    assert_eq!(flagged_lines(src, "Cargo.toml"), Vec::<usize>::new());
}

#[test]
fn package_json_unpinned_git_specs_are_flagged_in_every_section() {
    let src = r#"{
  "dependencies": {
    "a": "github:o/a",
    "b": "gitlab:o/b",
    "c": "bitbucket:o/c",
    "d": "git+https://x/d.git",
    "e": "git://x/e.git",
    "f": "o/f"
  },
  "devDependencies": { "g": "github:o/g" },
  "optionalDependencies": { "h": "github:o/h" },
  "peerDependencies": { "i": "github:o/i" },
  "overrides": { "j": "github:o/j" }
}
"#;
    assert_eq!(
        flagged_lines(src, "package.json"),
        [3, 4, 5, 6, 7, 8, 10, 11, 12]
    );
}

#[test]
fn package_json_git_spec_with_a_fragment_is_silent() {
    let src = r#"{
  "dependencies": {
    "a": "github:o/a#3f2a9c1e5b7d4f6a8c0e2b4d6f8a0c2e4b6d8f0a",
    "b": "git+https://x/b.git#semver:^1.2.0",
    "c": "github:o/c#main",
    "d": "o/d#v1.2.0"
  }
}
"#;
    assert_eq!(flagged_lines(src, "package.json"), Vec::<usize>::new());
}

#[test]
fn package_json_registry_and_local_specs_are_silent() {
    let src = r#"{
  "dependencies": {
    "a": "^1.2.0",
    "b": "latest",
    "c": "file:../x",
    "d": "link:../y",
    "e": "workspace:*",
    "f": "npm:other@^1",
    "g": "./local",
    "h": "https://x/y/z.tgz",
    "i": "vendor/pkg.tgz",
    "j": "@scope/pkg"
  }
}
"#;
    assert_eq!(flagged_lines(src, "package.json"), Vec::<usize>::new());
}

#[test]
fn unparseable_manifest_and_other_files_are_silent() {
    let git_toml = "[dependencies]\na = { git = \"https://x/a\" }\n";
    for (src, path) in [
        (
            "[dependencies\na = { git = \"https://x/a\" }\n",
            "Cargo.toml",
        ),
        (git_toml, "foo.toml"),
        (
            r#"{ "dependencies": { "a": "github:o/a" } }"#,
            "tsconfig.json",
        ),
    ] {
        assert_eq!(flagged_lines(src, path), Vec::<usize>::new(), "{path}");
    }
}
