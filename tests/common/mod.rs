//! Shared helpers for E2E tests.
// Each test binary uses a subset of these helpers.
#![allow(dead_code)]

use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;

/// Write a TS file in a temp dir and return the dir + path.
/// The TempDir must be held by the caller — its Drop deletes the directory.
pub fn write_ts_file(name: &str, content: &str) -> (TempDir, PathBuf) {
    let dir = TempDir::new().expect("failed to create temp dir");
    let path = dir.path().join(name);
    fs::write(&path, content).expect("failed to write fixture");
    (dir, path)
}

/// A `comply` command whose `$HOME` and `$XDG_CACHE_HOME` are in the target dir.
/// Its telemetry lands there, not in `~/.comply`, and so do its caches and
/// the tsrs it installs when the host has none.
/// E2E fixtures must never pollute real stats.
pub fn comply() -> assert_cmd::Command {
    let mut command = assert_cmd::Command::cargo_bin("comply").expect("comply binary");
    command.env("HOME", env!("CARGO_TARGET_TMPDIR"));
    command.env(
        "XDG_CACHE_HOME",
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("xdg-cache"),
    );
    command
}

/// A dir holding a fake `oxlint` 1.98.0 that lints nothing.
/// Each lint call appends its arguments to `argv.log` there.
/// Type-aware calls append `$OXLINT_TSGOLINT_PATH` to `handoff.txt`.
#[cfg(unix)]
pub fn fake_oxlint_dir() -> TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().expect("failed to create temp dir");
    let script = dir.path().join("oxlint");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             [ \"$1\" = --version ] && {{ echo 'Version: 1.98.0'; exit 0; }}\n\
             echo \"$*\" >> '{}'\n\
             case \" $* \" in *' --type-aware '*) echo \"$OXLINT_TSGOLINT_PATH\" >> '{handoff}';; esac\n\
             echo '{{\"diagnostics\":[]}}'\n",
            dir.path().join("argv.log").display(),
            handoff = dir.path().join("handoff.txt").display(),
        ),
    )
    .expect("failed to write fake oxlint");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod fake oxlint");
    dir
}

/// `PATH` with the fake oxlint first, then the host's.
pub fn path_with(fake_oxlint: &TempDir) -> String {
    format!(
        "{}:{}",
        fake_oxlint.path().display(),
        std::env::var("PATH").expect("PATH is set")
    )
}

/// A `package.json` and a local `bin` of `package` in `root`, linked from
/// `node_modules/.bin` by a relative link as npm does.
/// Its `exports` hold no checker API.
#[cfg(unix)]
pub fn install_local_backend(root: &std::path::Path, package: &str, version: &str, bin: &str) {
    use std::os::unix::fs::PermissionsExt;
    let package_dir = root.join("node_modules").join(package);
    fs::create_dir_all(package_dir.join("bin")).unwrap();
    fs::create_dir_all(root.join("node_modules/.bin")).unwrap();
    fs::write(root.join("package.json"), r#"{"name":"fixture"}"#).unwrap();
    fs::write(
        package_dir.join("package.json"),
        format!(
            r#"{{"name":"{package}","version":"{version}","exports":{{"./package.json":"./package.json"}}}}"#
        ),
    )
    .unwrap();
    let target = package_dir.join("bin").join(bin);
    fs::write(&target, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(
        std::path::Path::new("..").join(package).join("bin").join(bin),
        root.join("node_modules/.bin").join(bin),
    )
    .unwrap();
}

/// Run git in `dir` and fail the test with its stderr if it does not succeed.
pub fn git(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git must be on PATH");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `git init` in `dir` with a committer identity.
pub fn git_init(dir: &std::path::Path) {
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.email", "t@example.com"]);
    git(dir, &["config", "user.name", "t"]);
}

/// Stage everything in `dir` and commit it.
pub fn git_commit_all(dir: &std::path::Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", message]);
}
