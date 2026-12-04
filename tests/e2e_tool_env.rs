//! The caller's cargo, rustup or oxlint setup hides no finding.
//! Each case guards against a skipped pass or another tool.

#[cfg(unix)]
#[path = "common/cargo_home.rs"]
mod cargo_home;
mod common;
#[path = "common/hermetic_git.rs"]
mod hermetic_git;

use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

const LEN_ZERO: &str = "pub fn is_none(v: &[u8]) -> bool {\n    v.len() == 0\n}\n";

const MANIFEST: &str =
    "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n";

/// A `no-useless-rename` finding, which `oxlint --fix` rewrites.
const USELESS_RENAME: &str =
    "export function f(o: { a: number }) { const { a: a } = o; return a; }\n";

fn git(dir: &Path, args: &[&str]) {
    let out = hermetic_git::command()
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

/// A repository at `root`: a `LEN_ZERO` crate, plus `files`.
/// Everything is staged.
fn staged_crate(root: &Path, files: &[(&str, &str)]) {
    fs::create_dir_all(root).unwrap();
    git(root, &["init", "-q"]);
    let all = [("Cargo.toml", MANIFEST), ("src/lib.rs", LEN_ZERO)];
    for (path, content) in all.iter().chain(files) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    git(root, &["add", "-A"]);
}

/// `comply --staged` in `root`, with `envs` set.
/// Cargo builds beside `root`, so the repository stays clean.
/// The rustup proxy of `cargo test` sets `RUSTUP_TOOLCHAIN`.
/// A commit hook's shell does not.
fn comply_staged(root: &Path, envs: &[(&str, &OsStr)]) -> (Option<i32>, String, String) {
    let target = root.with_file_name("target");
    let beside = [("CARGO_TARGET_DIR", target.as_os_str())];
    comply_staged_with(root, &[&beside[..], envs].concat())
}

/// `comply --staged` in `root`, with only `envs` set.
/// Cargo builds in `root/target`.
fn comply_staged_with(root: &Path, envs: &[(&str, &OsStr)]) -> (Option<i32>, String, String) {
    let mut cmd = common::comply();
    cmd.current_dir(root)
        .env_remove("RUSTUP_TOOLCHAIN")
        .arg("--staged");
    for (name, value) in envs {
        cmd.env(name, value);
    }
    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code(), stdout, stderr)
}

/// Asserts the run reported the `LEN_ZERO` finding, and only it.
fn assert_len_zero_found(case: &str, (code, stdout, stderr): &(Option<i32>, String, String)) {
    assert_eq!(*code, Some(1), "{case}: {stdout}{stderr}");
    let findings = stdout.matches("clippy::len_zero").count();
    assert_eq!(findings, 1, "{case}: {stdout}{stderr}");
}

/// One case: its name, files and variables.
type Case<'a> = (
    &'a str,
    &'a [(&'a str, &'a str)],
    &'a [(&'a str, &'a OsStr)],
);

/// An executable shell script at `path`.
#[cfg(unix)]
fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A rustc wrapper that drops clippy-driver, so plain rustc runs.
const SKIP_CLIPPY: &str = "case \"$1\" in *clippy-driver) shift;; esac\nexec \"$@\"";

// A wrapper that drops clippy-driver would hide every finding.
#[cfg(unix)]
#[test]
fn a_wrapper_from_the_environment_skips_no_finding() {
    for var in [
        "RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    ] {
        let dir = TempDir::new().unwrap();
        let wrapper = dir.path().join("skip-clippy");
        script(&wrapper, SKIP_CLIPPY);
        let repo = dir.path().join("repo");
        staged_crate(&repo, &[]);
        let run = comply_staged(&repo, &[(var, wrapper.as_os_str())]);
        assert_len_zero_found(var, &run);
    }
}

// An alias never runs another command as a tool.
#[test]
fn a_cargo_alias_stands_in_for_no_tool() {
    let cases: [Case<'_>; 4] = [
        (
            "clippy alias in config",
            &[(".cargo/config.toml", "[alias]\nclippy = \"check\"\n")],
            &[],
        ),
        (
            "CARGO_ALIAS_CLIPPY",
            &[],
            &[("CARGO_ALIAS_CLIPPY", OsStr::new("check"))],
        ),
        (
            "shear alias in config",
            &[(".cargo/config.toml", "[alias]\nshear = \"help\"\n")],
            &[],
        ),
        (
            "CARGO_ALIAS_SHEAR",
            &[],
            &[("CARGO_ALIAS_SHEAR", OsStr::new("help"))],
        ),
    ];
    for (case, files, envs) in cases {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        staged_crate(&repo, files);
        assert_len_zero_found(case, &comply_staged(&repo, envs));
    }
}

// Cargo's own `check` wins over an alias of that name.
// A denied lint makes comply run that pass.
#[test]
fn a_check_alias_is_shadowed_by_cargo_check() {
    let denied = format!("#![deny(clippy::len_zero)]\n{LEN_ZERO}");
    let check = OsStr::new("metadata --no-deps --format-version=1");
    let cases: [Case<'_>; 2] = [
        (
            "check alias in config",
            &[
                ("src/lib.rs", denied.as_str()),
                (
                    ".cargo/config.toml",
                    "[alias]\ncheck = \"metadata --no-deps --format-version=1\"\n",
                ),
            ],
            &[],
        ),
        (
            "CARGO_ALIAS_CHECK",
            &[("src/lib.rs", denied.as_str())],
            &[("CARGO_ALIAS_CHECK", check)],
        ),
    ];
    for (case, files, envs) in cases {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        staged_crate(&repo, files);
        assert_len_zero_found(case, &comply_staged(&repo, envs));
    }
}

// The caller's compiler or cargo may be any binary.
// It never runs, even one that passes through.
#[cfg(unix)]
#[test]
fn a_compiler_from_the_environment_never_runs() {
    for (var, real) in [
        ("RUSTC", "rustc"),
        ("CARGO_BUILD_RUSTC", "rustc"),
        ("CARGO", "cargo"),
    ] {
        let dir = TempDir::new().unwrap();
        let ran = dir.path().join("ran");
        let impostor = dir.path().join("impostor");
        script(
            &impostor,
            &format!("touch '{}'\nexec {real} \"$@\"", ran.display()),
        );
        let repo = dir.path().join("repo");
        staged_crate(&repo, &[]);
        let run = comply_staged(&repo, &[(var, impostor.as_os_str())]);
        assert_len_zero_found(var, &run);
        assert!(!ran.exists(), "{var} ran the impostor");
    }
}

// The caller's toolchain may be a directory of fakes.
#[cfg(unix)]
#[test]
fn a_toolchain_from_the_environment_does_not_apply() {
    let dir = TempDir::new().unwrap();
    let toolchain = dir.path().join("toolchain");
    for tool in ["cargo", "cargo-clippy", "clippy-driver", "rustc"] {
        script(&toolchain.join("bin").join(tool), "exit 0");
    }
    let repo = dir.path().join("repo");
    staged_crate(&repo, &[]);
    let run = comply_staged(&repo, &[("RUSTUP_TOOLCHAIN", toolchain.as_os_str())]);
    assert_len_zero_found("RUSTUP_TOOLCHAIN", &run);
}

// A cargo config's compiler or wrapper could skip clippy.
// None runs, from the repository or the global config.
#[cfg(unix)]
#[test]
fn a_compiler_in_a_cargo_config_never_runs() {
    for key in ["rustc", "rustc-wrapper", "rustc-workspace-wrapper"] {
        for is_global in [false, true] {
            let dir = TempDir::new().unwrap();
            let ran = dir.path().join("ran");
            let tool = dir.path().join("bin/tool");
            script(&tool, &format!("touch '{}'\nexit 1", ran.display()));
            let config = format!("[build]\n{key} = \"{}\"\n", tool.display());
            let repo = dir.path().join("repo");
            let home = dir.path().join("cargo-home");
            let case = format!("{key}, global: {is_global}");
            let run = if is_global {
                cargo_home::with_tools(&home, &["rustup", "cargo-shear"]);
                fs::write(home.join("config.toml"), &config).unwrap();
                staged_crate(&repo, &[]);
                comply_staged(&repo, &[("CARGO_HOME", home.as_os_str())])
            } else {
                staged_crate(&repo, &[(".cargo/config.toml", &config)]);
                comply_staged(&repo, &[])
            };
            assert_len_zero_found(&case, &run);
            assert!(!ran.exists(), "{case} ran: {}{}", run.1, run.2);
        }
    }
}

// A cargo first on PATH never runs comply's passes.
// comply runs the pinned toolchain's own binaries.
#[cfg(unix)]
#[test]
fn a_cargo_first_on_path_never_runs() {
    assert_first_on_path_never_runs(&["cargo", "cargo-clippy", "clippy-driver", "rustc"], &[]);
}

// A rustup first on PATH never names comply's toolchain.
// comply runs the one in CARGO_HOME.
#[cfg(unix)]
#[test]
fn a_rustup_first_on_path_never_runs() {
    assert_first_on_path_never_runs(&["rustup"], &[]);
}

// A cargo-shear first on PATH never judges dependencies.
// comply runs the one in CARGO_HOME.
#[cfg(unix)]
#[test]
fn a_cargo_shear_first_on_path_never_runs() {
    assert_first_on_path_never_runs(&["cargo-shear"], &[]);
}

/// A build script that has cargo run `cargo-clippy` by name.
const CLIPPY_BY_NAME: &str = "fn main() {\n    \
    let cargo = std::env::var_os(\"CARGO\").unwrap();\n    \
    let run = std::process::Command::new(cargo).args([\"clippy\", \"--version\"]).status();\n    \
    assert!(run.is_ok_and(|status| status.success()));\n}\n";

// cargo looks a subcommand up on PATH.
// A cargo-clippy first on the caller's PATH never runs.
#[cfg(unix)]
#[test]
fn cargo_finds_its_subcommands_in_the_toolchain_first() {
    assert_first_on_path_never_runs(&["cargo-clippy"], &[("build.rs", CLIPPY_BY_NAME)]);
}

/// Fakes of `tools`, first on `PATH`, never run.
/// The finding in a crate with `files` stays.
#[cfg(unix)]
fn assert_first_on_path_never_runs(tools: &[&str], files: &[(&str, &str)]) {
    let dir = TempDir::new().unwrap();
    let ran = dir.path().join("ran");
    let bin = dir.path().join("bin");
    for tool in tools {
        script(
            &bin.join(tool),
            &format!("touch '{}'\nexit 1", ran.display()),
        );
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(bin).chain(std::env::split_paths(&path));
    let path = std::env::join_paths(dirs).unwrap();
    let repo = dir.path().join("repo");
    staged_crate(&repo, files);
    let run = comply_staged(&repo, &[("PATH", path.as_os_str())]);
    let case = format!("{tools:?} first on PATH");
    assert_len_zero_found(&case, &run);
    assert!(!ran.exists(), "{case} ran: {}{}", run.1, run.2);
}

// rustup or cargo-shear missing from CARGO_HOME.
// comply names where it looked, and never tries PATH.
#[cfg(unix)]
#[test]
fn a_tool_missing_from_cargo_home_is_named() {
    for (installed, missing) in [(&[][..], "rustup"), (&["rustup"][..], "cargo-shear")] {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("cargo-home");
        cargo_home::with_tools(&home, installed);
        let repo = dir.path().join("repo");
        staged_crate(&repo, &[]);
        let (code, stdout, stderr) = comply_staged(&repo, &[("CARGO_HOME", home.as_os_str())]);
        let expected = home.join("bin").join(missing);
        assert_eq!(code, Some(2), "{missing}: {stdout}{stderr}");
        let named = format!("comply runs it only from {}", expected.display());
        assert!(stderr.contains(&named), "{missing}: {stderr}");
    }
}

/// Links `repo/target` to `dest`, as mbx does.
#[cfg(unix)]
fn link_target(repo: &Path, dest: &Path) {
    std::os::unix::fs::symlink(dest, repo.join("target")).unwrap();
}

// mbx restores cached units into the `target` it links.
// comply never builds there, so it cannot replay them.
#[cfg(unix)]
#[test]
fn a_linked_target_gets_a_directory_of_comply_s_own() {
    let dir = TempDir::new().unwrap();
    let view = dir.path().join("view");
    fs::create_dir_all(&view).unwrap();
    let repo = dir.path().join("repo");
    staged_crate(&repo, &[]);
    link_target(&repo, &view);
    assert_len_zero_found("linked target", &comply_staged_with(&repo, &[]));
    let built: Vec<_> = fs::read_dir(&view)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(built, ["comply"]);
}

/// Where mbx keeps target views, under a home.
#[cfg(unix)]
const MBX_VIEWS: &str = if cfg!(target_os = "macos") {
    "Library/Caches/mbx/targets/v1/view"
} else {
    ".cache/mbx/targets/v1/view"
};

// `mbx gc` removes a view and leaves its link.
// comply then stopped on "Not a directory".
// Outside the account's store, comply names the link and refuses.
#[cfg(unix)]
#[test]
fn a_dangling_target_outside_the_account_s_mbx_store_is_refused() {
    let dir = TempDir::new().unwrap();
    let gone = dir.path().join("gone/view");
    assert_dangling_refused(&dir.path().join("repo-outside"), &gone, &[]);
    let home = dir.path().join("home");
    let fake_home = [("HOME", home.as_os_str())];
    let repo = dir.path().join("repo-fake-home");
    assert_dangling_refused(&repo, &home.join(MBX_VIEWS), &fake_home);
    let xdg = dir.path().join("xdg");
    let xdg_store = xdg.join("mbx/targets/v1/view");
    let xdg_cache = [("XDG_CACHE_HOME", xdg.as_os_str())];
    assert_dangling_refused(&dir.path().join("repo-xdg"), &xdg_store, &xdg_cache);
}

/// `repo`'s `target` dangles to `dest`, under `envs`.
/// comply names the link and its target, then refuses.
/// It creates nothing.
#[cfg(unix)]
fn assert_dangling_refused(repo: &Path, dest: &Path, envs: &[(&str, &OsStr)]) {
    staged_crate(repo, &[]);
    link_target(repo, dest);
    let (code, stdout, stderr) = comply_staged_with(repo, envs);
    let case = dest.display();
    assert_eq!(code, Some(2), "{case}: {stdout}{stderr}");
    for named in [repo.join("target"), dest.to_path_buf()] {
        let named = named.display().to_string();
        assert!(stderr.contains(&named), "{case}: {named} unnamed: {stderr}");
    }
    assert!(!dest.exists(), "comply created {case}");
}

// A refused toolchain is not present.
// --fix stops with its reason, never warns and re-lints.
#[test]
fn a_refused_toolchain_stops_fix_with_its_reason() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    let pinned = "[toolchain]\npath = \"/nonexistent/tc\"\n";
    staged_crate(&repo, &[("rust-toolchain.toml", pinned)]);
    let output = common::comply()
        .current_dir(&repo)
        .env("CARGO_TARGET_DIR", dir.path().join("target"))
        .env_remove("RUSTUP_TOOLCHAIN")
        .args(["--fix", "."])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("toolchain.path"), "{stderr}");
    assert!(!stderr.contains("re-linting"), "{stderr}");
    assert!(!stderr.contains("not found"), "{stderr}");
    let lib = fs::read_to_string(repo.join("src/lib.rs")).unwrap();
    assert_eq!(lib, LEN_ZERO);
}

// A toolchain file above the repository is not its own.
// Its path neither breaks nor swaps the whole toolchain.
#[test]
fn a_toolchain_file_above_the_repository_changes_nothing() {
    let dir = TempDir::new().unwrap();
    let above = "[toolchain]\npath = \"/nonexistent/toolchain\"\n";
    fs::write(dir.path().join("rust-toolchain.toml"), above).unwrap();
    let repo = dir.path().join("repo");
    staged_crate(&repo, &[]);
    assert_len_zero_found("above", &comply_staged(&repo, &[]));
}

/// A channel no rustup installs.
const ABSENT_CHANNEL: &str = "comply-no-such-channel";

// The repository's toolchain file names the channel.
// A one-line TOML file is TOML, as rustup reads it.
#[test]
fn the_repository_toolchain_file_pins_the_channel() {
    let cases = [
        ("rust-toolchain", format!("{ABSENT_CHANNEL}\n")),
        (
            "rust-toolchain.toml",
            format!("[toolchain]\nchannel = \"{ABSENT_CHANNEL}\"\n"),
        ),
        (
            "rust-toolchain.toml",
            format!("toolchain.channel = \"{ABSENT_CHANNEL}\"\n"),
        ),
    ];
    for (name, text) in cases {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        staged_crate(&repo, &[(name, text.as_str())]);
        let (code, stdout, stderr) = comply_staged(&repo, &[]);
        assert_eq!(code, Some(2), "{text}: {stdout}{stderr}");
        let named = format!("the {ABSENT_CHANNEL} toolchain");
        assert!(stderr.contains(&named), "{text}: {stderr}");
    }
}

// rustup refuses an empty toolchain file.
// comply refuses it too, never running the default toolchain.
#[test]
fn an_empty_toolchain_file_is_refused() {
    for name in ["rust-toolchain", "rust-toolchain.toml"] {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        staged_crate(&repo, &[(name, "\n")]);
        let (code, stdout, stderr) = comply_staged(&repo, &[]);
        assert_eq!(code, Some(2), "{name}: {stdout}{stderr}");
        assert!(stderr.contains("is empty"), "{name}: {stderr}");
    }
}

/// The directory of the toolchain these tests run.
fn toolchain_bin() -> std::path::PathBuf {
    let rustup = common::cargo_home().join("bin").join("rustup");
    let output = std::process::Command::new(rustup)
        .args(["which", "cargo"])
        .output()
        .unwrap();
    let cargo = String::from_utf8(output.stdout).unwrap();
    Path::new(cargo.trim()).parent().unwrap().to_path_buf()
}

// A pinned toolchain without clippy gets its own remedy.
// The remedy names the pinned toolchain, not the default.
#[cfg(unix)]
#[test]
fn a_pinned_toolchain_without_clippy_names_its_remedy() {
    let dir = TempDir::new().unwrap();
    let rustup_home = dir.path().join("rustup-home");
    let bin = rustup_home.join("toolchains/comply-noclippy/bin");
    fs::create_dir_all(&bin).unwrap();
    let real = toolchain_bin();
    for tool in ["cargo", "rustc"] {
        std::os::unix::fs::symlink(real.join(tool), bin.join(tool)).unwrap();
    }
    let repo = dir.path().join("repo");
    staged_crate(&repo, &[("rust-toolchain", "comply-noclippy\n")]);
    let home = [("RUSTUP_HOME", rustup_home.as_os_str())];
    let (code, stdout, stderr) = comply_staged(&repo, &home);
    assert_eq!(code, Some(2), "{stdout}{stderr}");
    let remedy = "rustup component add clippy --toolchain comply-noclippy";
    assert!(stderr.contains(remedy), "{stderr}");
}

// The repository's toolchain file wins over the caller's choice.
// clippy runs from the pinned toolchain.
#[cfg(unix)]
#[test]
fn a_pinned_toolchain_runs_clippy() {
    let dir = TempDir::new().unwrap();
    let rustup_home = dir.path().join("rustup-home");
    let bin = rustup_home.join("toolchains/comply-pinned/bin");
    fs::create_dir_all(&bin).unwrap();
    let real = toolchain_bin();
    for tool in ["cargo", "rustc", "cargo-clippy", "clippy-driver"] {
        std::os::unix::fs::symlink(real.join(tool), bin.join(tool)).unwrap();
    }
    let repo = dir.path().join("repo");
    staged_crate(&repo, &[("rust-toolchain", "comply-pinned\n")]);
    let envs = [
        ("RUSTUP_HOME", rustup_home.as_os_str()),
        ("RUSTUP_TOOLCHAIN", OsStr::new(ABSENT_CHANNEL)),
    ];
    assert_len_zero_found("pinned", &comply_staged(&repo, &envs));
}

// A cargo config that hides findings stops `--fix` early.
// The refusal comes before any fixer writes.
#[test]
fn a_hiding_cargo_config_stops_fix_before_any_fixer() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    let hiding = "[build]\nrustflags = [\"-Awarnings\"]\n";
    let files = [(".cargo/config.toml", hiding), ("web/a.ts", USELESS_RENAME)];
    staged_crate(&repo, &files);
    common::without_type_aware_rules(&repo);
    let output = common::comply()
        .current_dir(&repo)
        .env("CARGO_TARGET_DIR", dir.path().join("target"))
        .args(["--fix", "."])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("(-Awarnings)"), "{stderr}");
    let script = fs::read_to_string(repo.join("web/a.ts")).unwrap();
    assert_eq!(script, USELESS_RENAME, "{stderr}");
}

// A remapped source path points findings at no judged file.
// Each remapping option is refused by name.
#[test]
fn a_rustflag_remapping_source_paths_is_refused() {
    for (flags, named) in [
        (
            "\"--remap-path-prefix=src=x\"",
            "(--remap-path-prefix=src=x)",
        ),
        (
            "\"--remap-path-prefix\", \"src=x\"",
            "(--remap-path-prefix)",
        ),
        ("\"--remap-path-scope=all\"", "(--remap-path-scope=all)"),
        ("\"-Zremap-cwd-prefix=x\"", "(-Zremap-cwd-prefix=x)"),
        ("\"-Z\", \"remap_path_scope=all\"", "(remap_path_scope=all)"),
    ] {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        let config = format!("[build]\nrustflags = [{flags}]\n");
        staged_crate(&repo, &[(".cargo/config.toml", &config)]);
        let (code, stdout, stderr) = comply_staged(&repo, &[]);
        assert_eq!(code, Some(2), "{flags}: {stdout}{stderr}");
        assert!(stderr.contains(named), "{flags}: {stderr}");
    }
}

// A toolchain named by path runs whatever binaries sit there.
#[test]
fn a_toolchain_named_by_path_in_the_repository_is_refused() {
    for (name, text) in [
        (
            "rust-toolchain.toml",
            "[toolchain]\npath = \"/nonexistent/tc\"\n",
        ),
        ("rust-toolchain", "/nonexistent/tc\n"),
    ] {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        staged_crate(&repo, &[(name, text)]);
        let (code, stdout, stderr) = comply_staged(&repo, &[]);
        assert_eq!(code, Some(2), "{name}: {stdout}{stderr}");
        assert!(stderr.contains("toolchain.path"), "{name}: {stderr}");
        assert!(stderr.contains(name), "{name}: {stderr}");
    }
}

// oxlint --fix reached none of its files.
// comply fails; it never warns, re-lints, then passes.
#[cfg(unix)]
#[test]
fn an_oxlint_fix_run_that_left_files_out_fails() {
    let (root, _) = common::write_ts_file("a.ts", "export const A = 1;\n");
    let bin = TempDir::new().unwrap();
    let node = bin.path().join("node");
    script(
        &node,
        "case \"$*\" in\n\
         *--fix*) echo '{\"diagnostics\": [], \"number_of_files\": 0}';;\n\
         *) echo '{\"diagnostics\": [], \"number_of_files\": 1}';;\n\
         esac",
    );
    let output = common::comply()
        .current_dir(root.path())
        .env("COMPLY_TEST_NODE", &node)
        .args(["--fix", "."])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let gap = "oxlint --fix reached 0 of the 1 file(s)";
    assert!(stderr.contains(gap), "{stderr}");
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(!stderr.contains("re-linting"), "{stderr}");
}

// oxlint must not read the cwd's .eslintignore, unknown to comply.
// Its fixer would skip the file in silence.
#[test]
fn oxlint_reads_no_ignore_file_of_its_own() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    common::without_type_aware_rules(root);
    fs::write(root.join(".eslintignore"), "sub/a.ts\n").unwrap();
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("sub/.eslintignore"), "other.ts\n").unwrap();
    fs::write(root.join("sub/a.ts"), USELESS_RENAME).unwrap();
    let output = common::comply()
        .current_dir(root)
        .args(["--fix", "sub"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let fixed = fs::read_to_string(root.join("sub/a.ts")).unwrap();
    assert!(fixed.contains("const { a } = o"), "{fixed}\n{stderr}");
    assert!(!stderr.contains("linted only"), "{stderr}");
}
