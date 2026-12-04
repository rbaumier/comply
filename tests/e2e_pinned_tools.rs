//! comply runs only the JavaScript tools it pins, by hash.
//! Neither the caller nor the judged project picks them.
#![cfg(unix)]

mod common;
#[path = "common/hermetic_git.rs"]
mod hermetic_git;

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// A `no-debugger` finding, then a floating promise.
const FLAWED: &str = "export async function work(): Promise<void> {}\n\n\
    export function run(): void {\n  debugger;\n  work();\n}\n";

fn git(dir: &Path, args: &[&str]) {
    let out = hermetic_git::command()
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git must be on PATH");
    assert!(out.status.success(), "git {args:?} failed");
}

/// A TypeScript project at `root`, holding `FLAWED` and `extra`.
/// Everything is staged.
fn project(root: &Path, extra: &[(&str, &str)]) {
    let tsconfig = "{\"compilerOptions\": {\"strict\": true}, \"include\": [\"src\"]}\n";
    let files = [
        ("package.json", "{\"name\": \"fx\", \"private\": true}\n"),
        ("tsconfig.json", tsconfig),
        ("src/a.ts", FLAWED),
    ];
    for (path, content) in files.iter().chain(extra) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
}

/// `comply --staged` in `root`, with `envs` set.
fn staged(root: &Path, envs: &[(&str, &OsStr)]) -> (Option<i32>, String, String) {
    let mut cmd = common::comply();
    cmd.current_dir(root).arg("--staged");
    for (name, value) in envs {
        cmd.env(name, value);
    }
    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code(), stdout, stderr)
}

/// An executable shell script at `path`.
fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Copies the tree at `from` to `to`, modes kept.
fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), dest).unwrap();
        }
    }
}

/// The pinned oxlint package in the tools cache `tools`.
fn oxlint_dir(tools: &Path) -> PathBuf {
    let found = fs::read_dir(tools).unwrap().find_map(|entry| {
        let path = entry.unwrap().path();
        let name = path.file_name()?.to_str()?;
        (name.starts_with("oxlint@1.90.0-") && path.is_dir()).then_some(path)
    });
    found.expect("the first run downloaded oxlint")
}

// A changed byte in a pinned tool refuses the run.
// The tool never runs.
#[test]
fn a_tampered_tool_file_is_refused_by_name() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    project(&root, &[]);
    let (code, stdout, stderr) = staged(&root, &[]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let shared = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cache/comply/js-tools");
    let cache = dir.path().join("cache");
    let tools = cache.join("comply/js-tools");
    copy_tree(&shared, &tools);
    let launcher = oxlint_dir(&tools).join("bin/oxlint");
    let marker = dir.path().join("ran");
    let mut text = fs::read_to_string(&launcher).unwrap();
    let write = "process.getBuiltinModule(\"node:fs\").writeFileSync";
    writeln!(
        text,
        "\n{write}({:?}, \"ran\");",
        marker.display().to_string()
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&launcher, text).unwrap();
    let (code, stdout, stderr) = staged(&root, &[("XDG_CACHE_HOME", cache.as_os_str())]);
    assert_eq!(code, Some(2), "{stdout}{stderr}");
    assert!(
        stderr.contains("bin/oxlint differs from its pinned sha256"),
        "{stderr}"
    );
    assert!(
        stderr.contains("the next run downloads it again"),
        "{stderr}"
    );
    assert!(!marker.exists(), "the tampered oxlint ran");
}

// A lockfile may only pick a release comply pins.
// typescript-go follows the same rule as oxlint.
// Outside a repository, the scanned directory holds it.
#[test]
fn a_lockfile_naming_an_unpinned_tool_is_refused() {
    let unpinned = [
        ("oxlint", "1.58.0"),
        ("@typescript/native-preview", "7.0.0-dev.20250101.1"),
    ];
    for (package, version) in unpinned {
        let (dir, _) = common::write_ts_file("a.ts", FLAWED);
        let lock = format!(
            "{{\"lockfileVersion\": 3, \"packages\": {{\"\": {{}}, \
             \"node_modules/{package}\": {{\"version\": \"{version}\"}}}}}}\n"
        );
        fs::write(dir.path().join("package-lock.json"), lock).unwrap();
        let output = common::comply().arg(dir.path()).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{package}: {stderr}");
        let named = format!("package-lock.json names {package} {version}");
        assert!(stderr.contains(&named), "{stderr}");
        assert!(
            stderr.contains("comply runs only oxlint 1.90.0"),
            "{stderr}"
        );
    }
}

/// The node `PATH` gives, by its own path.
fn real_node() -> PathBuf {
    let out = std::process::Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .expect("node must be on PATH");
    PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
}

// A lockfile naming a pinned older oxlint gets that release.
// Its tsgolint is the one released with it.
#[test]
fn a_lockfile_naming_a_pinned_older_oxlint_runs_it() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    let lock = "{\"lockfileVersion\": 3, \"packages\": {\"\": {}, \
                \"node_modules/oxlint\": {\"version\": \"1.83.0\"}}}\n";
    project(&root, &[("package-lock.json", lock)]);
    let log = dir.path().join("runs.log");
    let node = dir.path().join("node");
    let record = format!("echo \"$1 $OXLINT_TSGOLINT_PATH\" >> '{}'", log.display());
    let real = real_node();
    script(
        &node,
        &format!("{record}\nexec '{}' \"$@\"", real.display()),
    );
    let (code, stdout, stderr) = staged(&root, &[("COMPLY_TEST_NODE", node.as_os_str())]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    for rule in ["[no-debugger]", "[no-floating-promises]"] {
        assert!(stdout.contains(rule), "{rule} missing:\n{stdout}{stderr}");
    }
    let runs = fs::read_to_string(&log).unwrap();
    let oxlint = runs.lines().find(|line| line.contains("/bin/oxlint"));
    let oxlint = oxlint.unwrap_or_else(|| panic!("oxlint never ran:\n{runs}"));
    assert!(oxlint.contains("/oxlint@1.83.0-"), "{oxlint}");
    assert!(oxlint.contains("@7.0.2001-"), "{oxlint}");
}

// The caller's preload, native module and tsgolint are ignored.
// None runs in place of what comply checked.
#[test]
fn the_callers_node_and_oxlint_variables_change_nothing() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    project(&root, &[]);
    let marks = dir.path().join("marks");
    fs::create_dir_all(&marks).unwrap();
    let preloaded = marks.join("preloaded");
    let preload = marks.join("preload.cjs");
    let write = format!(
        "require(\"node:fs\").writeFileSync({:?}, \"ran\");\n",
        preloaded
    );
    fs::write(&preload, write).unwrap();
    let tsgolint = marks.join("tsgolint");
    let tsgolint_ran = marks.join("tsgolint-ran");
    script(
        &tsgolint,
        &format!("echo ran > '{}'", tsgolint_ran.display()),
    );
    let options = format!("--require {}", preload.display());
    let missing = marks.join("missing.node");
    let envs = [
        ("NODE_OPTIONS", OsStr::new(&options)),
        ("NAPI_RS_NATIVE_LIBRARY_PATH", missing.as_os_str()),
        ("OXLINT_TSGOLINT_PATH", tsgolint.as_os_str()),
    ];
    let (code, stdout, stderr) = staged(&root, &envs);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    for rule in ["[no-debugger]", "[no-floating-promises]"] {
        assert!(stdout.contains(rule), "{rule} missing:\n{stdout}{stderr}");
    }
    assert!(!preloaded.exists(), "the caller's preload ran");
    assert!(!tsgolint_ran.exists(), "the caller's tsgolint ran");
}

// The project's node is never taken from PATH.
// Named outright, it is refused.
#[test]
fn a_node_inside_the_project_is_refused() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    project(&root, &[]);
    let bin = root.join("node_modules/.bin");
    fs::create_dir_all(&bin).unwrap();
    let marker = dir.path().join("ran");
    let node = bin.join("node");
    script(&node, &format!("echo ran > '{}'", marker.display()));
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(bin).chain(std::env::split_paths(&inherited));
    let path = std::env::join_paths(dirs).unwrap();
    let (code, stdout, stderr) = staged(&root, &[("PATH", path.as_os_str())]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(!marker.exists(), "the project's node ran from PATH");
    let named = [
        ("PATH", path.as_os_str()),
        ("COMPLY_TEST_NODE", node.as_os_str()),
    ];
    let (code, stdout, stderr) = staged(&root, &named);
    assert_eq!(code, Some(2), "{stdout}{stderr}");
    assert!(
        stderr.contains("comply never runs a node the project holds"),
        "{stderr}"
    );
    assert!(!marker.exists(), "the project's node ran");
}

// Outside a repository, the scanned directory is the project.
// Its node is refused, though no file sits beside it.
#[test]
fn a_node_inside_a_scanned_directory_is_refused() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.ts"), FLAWED).unwrap();
    let marker = dir.path().join("ran");
    let node = dir.path().join("node");
    script(&node, &format!("echo ran > '{}'", marker.display()));
    let output = common::comply()
        .arg(dir.path())
        .env("COMPLY_TEST_NODE", &node)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("comply never runs a node the project holds"),
        "{stderr}"
    );
    assert!(!marker.exists(), "the scanned directory's node ran");
}
