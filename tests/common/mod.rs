//! Shared helpers for E2E tests.

use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// A comply.toml that opts a fixture out of type-aware rules.
/// Those rules need a tsconfig, which a temp fixture lacks.
const WITHOUT_TYPE_AWARE: &str = "\
[rules.no-duplicate-type-definition]
disabled = true

[rules.no-redundant-nullish-coalescing-null]
disabled = true

[rules.ts-no-in-operator]
disabled = true

[rules.ts-no-typeof-operator]
disabled = true
";

/// Opt the fixture in `dir` out of type-aware rules.
pub fn without_type_aware_rules(dir: &Path) {
    config_without_type_aware_rules(dir, "");
}

/// Write a comply.toml of `own_config` plus that same opt-out.
/// A fixture with its own rules must keep the opt-out.
/// Overwriting the file `without_type_aware_rules` wrote would drop it.
pub fn config_without_type_aware_rules(dir: &Path, own_config: &str) {
    fs::write(
        dir.join("comply.toml"),
        format!("{own_config}\n{WITHOUT_TYPE_AWARE}"),
    )
    .expect("failed to write comply.toml");
}

/// Write a TS file in a temp dir and return the dir + path.
/// The TempDir must be held by the caller — its Drop deletes the directory.
pub fn write_ts_file(name: &str, content: &str) -> (TempDir, PathBuf) {
    let dir = TempDir::new().expect("failed to create temp dir");
    without_type_aware_rules(dir.path());
    let path = dir.path().join(name);
    fs::write(&path, content).expect("failed to write fixture");
    (dir, path)
}

/// A `comply` command whose `$HOME` is the target dir.
/// Its cache lies there too.
/// Its telemetry lands there, not in `~/.comply`.
/// E2E fixtures must never pollute real stats or caches.
pub fn comply() -> assert_cmd::Command {
    let mut command = assert_cmd::Command::cargo_bin("comply").expect("comply binary");
    command.env("HOME", env!("CARGO_TARGET_TMPDIR"));
    command.env(
        "XDG_CACHE_HOME",
        concat!(env!("CARGO_TARGET_TMPDIR"), "/cache"),
    );
    // Same-named fixtures in one target dir share artifacts.
    command.env_remove("CARGO_TARGET_DIR");
    // comply finds rustup there, not under the fake `$HOME`.
    command.env("CARGO_HOME", cargo_home());
    for key in hook_vars() {
        command.env_remove(key);
    }
    command
}

/// The `GIT_*` variables of this process, set by git hooks.
/// They would point git at the outer repository.
pub fn hook_vars() -> Vec<std::ffi::OsString> {
    std::env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| key.to_string_lossy().starts_with("GIT_"))
        .collect()
}

/// The `CARGO_HOME` the tests run under.
pub fn cargo_home() -> PathBuf {
    std::env::var_os("CARGO_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".cargo"))
}
