//! E2E tests for CLI behavior — exit codes, help, suppressions, output format.

mod common;

use common::write_ts_file;
use predicates::prelude::*;
use tempfile::TempDir;

#[test]
fn exit_code_zero_on_clean_file() {
    // Minimal clean file — suppress dead-export since this is an isolated test file.
    let (_dir, path) = write_ts_file(
        "clean.ts",
        "// comply-ignore: dead-export — isolated test file\n\
         export const GREETING = \"hello\";\n",
    );
    // Colocated test file so the colocated-tests rule doesn't fire.
    std::fs::write(
        path.with_file_name("clean.test.ts"),
        "test('ok', () => {});\n",
    )
    .unwrap();
    common::comply().arg(&path).assert().success();
}

#[test]
fn exit_code_one_on_violations() {
    let (_dir, path) = write_ts_file(
        "bad.ts",
        "function handleClick() { throw new Error('boom'); }\n",
    );
    common::comply().arg(&path).assert().code(1);
}

#[test]
fn comply_ignore_suppresses_diagnostic() {
    let source = "// comply-ignore: no-throw — legacy migration path\nfunction f() { throw new Error('x'); }\n";
    let (_dir, path) = write_ts_file("ignored.ts", source);
    common::comply()
        .arg(&path)
        .assert()
        .stdout(predicate::str::contains("no-throw").not());
}

#[test]
fn comply_ignore_without_justification_is_flagged() {
    let source = "// comply-ignore: no-throw\nfunction f() { return 1; }\n";
    let (_dir, path) = write_ts_file("bad_ignore.ts", source);
    common::comply()
        .arg(&path)
        .assert()
        .stdout(predicate::str::contains(
            "comply-ignore-missing-justification",
        ));
}

#[test]
fn help_flag_prints_usage() {
    common::comply()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Your code will comply"));
}

#[test]
fn unknown_extension_is_skipped_silently() {
    let (_dir, path) = write_ts_file("file.txt", "throw new Error('x');\n");
    common::comply()
        .arg(&path)
        .assert()
        .success()
        .stdout(predicate::str::contains("no files to lint"));
}

#[test]
fn empty_directory_returns_clean() {
    let dir = TempDir::new().unwrap();
    common::comply().arg(dir.path()).assert().success();
}

// Regression for #5941: type-aware is on by default, but a project with no
// tsconfig.json has nothing to type-check — that must stay a graceful skip,
// never a hard failure. Only an explicit toolchain-config gap (missing node /
// the tsrs checker API) fails loud.
//
// The graceful no-tsconfig skip is only reached after the node-availability
// check passes, so the contract has a node precondition: with `node` on PATH
// the run prints the graceful no-tsconfig skip; without it, fail-loud
// correctly bails with a message that names the node gap. Asserting on either
// stderr message keeps the test robust to node-absence while still surfacing a
// real regression (a no-tsconfig run failing for some *other* reason).
#[test]
fn no_tsconfig_does_not_fail_type_aware() {
    let (_dir, path) = write_ts_file(
        "no_tsconfig.ts",
        "// comply-ignore: dead-export — isolated test file\n\
         export const GREETING = \"hello\";\n",
    );
    std::fs::write(
        path.with_file_name("no_tsconfig.test.ts"),
        "test('ok', () => {});\n",
    )
    .unwrap();
    common::comply().arg(&path).assert().stderr(
        predicate::str::contains("no tsconfig.json found")
            .or(predicate::str::contains("needs Node.js on PATH")),
    );
}

#[test]
fn output_format_matches_eslint_pattern() {
    let (_dir, path) = write_ts_file("err.ts", "function f() { throw 1; }\n");
    common::comply()
        .arg(&path)
        .assert()
        .stdout(predicate::str::is_match(r":\d+:\d+: (error|warning) \[").unwrap());
}

#[test]
fn explain_and_list_know_the_cross_file_rules_issue_8611() {
    let ids = [
        "no-duplicate-function",
        "no-clones",
        "no-duplicate-comments",
    ];
    for id in ids {
        common::comply()
            .args(["explain", id])
            .assert()
            .success()
            .stdout(predicate::str::contains(id));
    }
    let listed = common::comply().arg("list").assert().success();
    let stdout = String::from_utf8_lossy(&listed.get_output().stdout);
    for id in ids {
        assert!(stdout.contains(id), "`comply list` omits {id}");
    }
}

#[test]
fn list_shows_no_require_imports_once_issue_8701() {
    let listed = common::comply().arg("list").assert().success();
    let stdout = String::from_utf8_lossy(&listed.get_output().stdout);
    let lines: Vec<&str> = stdout
        .lines()
        .filter(|line| line.contains("no-require-imports"))
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("typescript/no-require-imports"),
        "{lines:?}"
    );
}

#[test]
fn jobs_rejects_zero_and_non_integers_naming_the_flag_issue_8702() {
    let (_dir, path) = write_ts_file("clean.ts", "export const GREETING = \"hello\";\n");
    for value in ["0", "two", "-1"] {
        common::comply()
            .arg("--jobs")
            .arg(value)
            .arg(&path)
            .assert()
            .code(2)
            .stderr(predicate::str::contains("--jobs"));
    }
}

/// PATH dir holding an executable `name` running the sh `script`.
/// Returns the dir, its `argv.log` and the new `PATH`.
#[cfg(unix)]
fn path_shim(name: &str, script: &str) -> (TempDir, std::path::PathBuf, String) {
    use std::os::unix::fs::PermissionsExt;

    let bin = TempDir::new().unwrap();
    let shim = bin.path().join(name);
    std::fs::write(&shim, format!("#!/bin/sh\n{script}")).unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap()
    );
    let log = bin.path().join("argv.log");
    (bin, log, path)
}

/// An `oxlint` logging each lint call's argv and cap variables.
/// comply runs oxlint groups in parallel, and `echo` writes a long line in
/// chunks, so a `mkdir` lock keeps each logged line whole.
#[cfg(unix)]
fn oxlint_shim() -> (TempDir, std::path::PathBuf, String) {
    path_shim(
        "oxlint",
        "if [ \"$1\" = --version ]; then echo 'Version: 1.98.0'; exit 0; fi\n\
         dir=\"$(dirname \"$0\")\"\n\
         while ! mkdir \"$dir/log.lock\" 2>/dev/null; do sleep 0.01; done\n\
         echo \"$* GOMAXPROCS=$GOMAXPROCS RAYON_NUM_THREADS=$RAYON_NUM_THREADS \
         CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS\" >> \"$dir/argv.log\"\n\
         rmdir \"$dir/log.lock\"\n\
         echo '{\"diagnostics\":[]}'\n",
    )
}

#[cfg(unix)]
#[test]
fn jobs_caps_oxlint_and_its_children_issue_8702() {
    let (_dir, file) = write_ts_file("app.ts", "export const GREETING = \"hello\";\n");
    let (_bin, log, path) = oxlint_shim();

    common::comply()
        .env("PATH", path)
        .args(["--jobs", "2"])
        .arg(&file)
        .assert()
        .stderr(predicate::str::contains("crashed unexpectedly").not());

    let argv = std::fs::read_to_string(&log).expect("no oxlint lint call");
    for line in argv.lines() {
        assert!(line.contains("--threads=2 "), "{line}");
        assert!(
            line.ends_with("GOMAXPROCS=2 RAYON_NUM_THREADS=2 CARGO_BUILD_JOBS=2"),
            "{line}"
        );
    }
}

#[cfg(unix)]
#[test]
fn without_jobs_oxlint_keeps_its_default_and_no_cap_is_set_issue_8702() {
    let (_dir, file) = write_ts_file("app.ts", "export const GREETING = \"hello\";\n");
    let (_bin, log, path) = oxlint_shim();

    common::comply()
        .env("PATH", path)
        .env_remove("GOMAXPROCS")
        .env_remove("RAYON_NUM_THREADS")
        .env_remove("CARGO_BUILD_JOBS")
        .arg(&file)
        .assert()
        .stderr(predicate::str::contains("crashed unexpectedly").not());

    let cores = std::thread::available_parallelism().unwrap();
    let argv = std::fs::read_to_string(&log).expect("no oxlint lint call");
    for line in argv.lines() {
        assert!(line.contains(&format!("--threads={cores} ")), "{line}");
        assert!(
            line.ends_with("GOMAXPROCS= RAYON_NUM_THREADS= CARGO_BUILD_JOBS="),
            "{line}"
        );
    }
}

#[cfg(unix)]
#[test]
fn jobs_caps_oxlint_fix_issue_8702() {
    let (_dir, file) = write_ts_file("app.ts", "export const GREETING = \"hello\";\n");
    let (_bin, log, path) = oxlint_shim();

    common::comply()
        .env("PATH", path)
        .args(["--fix", "--jobs", "2"])
        .arg(&file)
        .assert()
        .stderr(predicate::str::contains("crashed unexpectedly").not());

    let argv = std::fs::read_to_string(&log).expect("no oxlint call");
    let fix_calls: Vec<&str> = argv.lines().filter(|l| l.starts_with("--fix ")).collect();
    assert!(!fix_calls.is_empty(), "no oxlint --fix call:\n{argv}");
    for line in fix_calls {
        assert!(line.contains("--threads=2 "), "{line}");
    }
}

/// oxlint pays its start-up per call.
/// Within the argument budget, each rule group runs once.
#[cfg(unix)]
#[test]
fn oxlint_lints_600_files_in_one_call_per_group() {
    let dir = TempDir::new().unwrap();
    for index in 0..600 {
        std::fs::write(
            dir.path().join(format!("f{index:03}.ts")),
            format!("export const value{index} = {index};\n"),
        )
        .unwrap();
    }
    let (_bin, log, path) = oxlint_shim();

    common::comply()
        .env("PATH", path)
        .arg(dir.path())
        .assert()
        .stderr(predicate::str::contains("crashed unexpectedly").not());

    let argv = std::fs::read_to_string(&log).expect("no oxlint lint call");
    assert!(!argv.is_empty(), "no oxlint lint call");
    for call in argv.lines() {
        let files = call.split_whitespace().filter(|arg| arg.ends_with(".ts")).count();
        assert_eq!(files, 600, "{call}");
    }
}

/// A one-crate Cargo project with a single `src/lib.rs`.
#[cfg(unix)]
fn one_crate_fixture() -> TempDir {
    let krate = TempDir::new().unwrap();
    std::fs::write(
        krate.path().join("Cargo.toml"),
        "[package]\nname = \"capped\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::create_dir(krate.path().join("src")).unwrap();
    std::fs::write(
        krate.path().join("src/lib.rs"),
        "pub fn one() -> u8 {\n    1\n}\n",
    )
    .unwrap();
    krate
}

#[cfg(unix)]
#[test]
fn jobs_caps_cargo_clippy_issue_8702() {
    let krate = one_crate_fixture();

    let (_bin, log, path) = path_shim(
        "cargo",
        "case \" $* \" in *' --version '*) echo 'cargo 1.90.0'; exit 0;; esac\n\
         echo \"$* CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS\" >> \"$(dirname \"$0\")/argv.log\"\n",
    );

    common::comply()
        .env("PATH", path)
        .args(["--jobs", "2"])
        .arg(krate.path())
        .assert()
        .stderr(predicate::str::contains("crashed unexpectedly").not());

    let argv = std::fs::read_to_string(&log).expect("no cargo call");
    let clippy = argv
        .lines()
        .find(|l| l.starts_with("clippy "))
        .unwrap_or_else(|| panic!("no cargo clippy call:\n{argv}"));
    assert!(clippy.ends_with("CARGO_BUILD_JOBS=2"), "{clippy}");
}

/// A failed clippy probe refuses the run.
/// No diagnostic reaches stdout.
#[cfg(unix)]
#[test]
fn missing_clippy_refuses_the_run() {
    let krate = one_crate_fixture();
    let (_bin, _log, path) = path_shim(
        "cargo",
        "case \" $* \" in *' clippy --version '*) exit 1;; *' --version '*) echo 'cargo 1.90.0'; exit 0;; esac\n",
    );

    common::comply()
        .env("PATH", path)
        .arg(krate.path())
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("rustup component add clippy"));
}

/// A `cargo` logging every non-probe argv, whose `clippy --version`
/// prints `clippy_version`.
#[cfg(unix)]
fn cargo_shim(clippy_version: &str) -> (TempDir, std::path::PathBuf, String) {
    path_shim(
        "cargo",
        &format!(
            "case \" $* \" in *' clippy --version '*) echo '{clippy_version}'; exit 0;; \
             *' --version '*) echo 'cargo 1.90.0'; exit 0;; esac\n\
             echo \"$*\" >> \"$(dirname \"$0\")/argv.log\"\n"
        ),
    )
}

/// The clippy call a shim logged whose argv contains `marker`.
#[cfg(unix)]
fn logged_clippy_call(log: &std::path::Path, marker: &str) -> Option<String> {
    let argv = std::fs::read_to_string(log).unwrap_or_default();
    argv.lines()
        .find(|l| l.starts_with("clippy ") && l.contains(marker))
        .map(str::to_owned)
}

/// Without `--keep-going`, one member failing to compile stops cargo from
/// linting the members still queued.
#[cfg(unix)]
#[test]
fn clippy_lint_runs_with_keep_going() {
    let krate = one_crate_fixture();
    let (_bin, log, path) = cargo_shim("clippy 0.1.96 (ac68faa20c 2026-05-25)");

    common::comply()
        .env("PATH", path)
        .arg(krate.path())
        .assert()
        .stderr(predicate::str::contains("crashed unexpectedly").not());

    let clippy =
        logged_clippy_call(&log, "--message-format=json").expect("no cargo clippy lint call");
    assert!(clippy.contains(" --keep-going "), "{clippy}");
}

/// Cargo before 1.74 rejects `--keep-going` with an empty stdout.
/// Running clippy anyway would report a false "clean".
#[cfg(unix)]
#[test]
fn outdated_clippy_refuses_the_run() {
    let krate = one_crate_fixture();
    let (_bin, log, path) = cargo_shim("clippy 0.1.73 (cc66ad468 2023-10-03)");

    common::comply()
        .env("PATH", path)
        .arg(krate.path())
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("too old"))
        .stderr(predicate::str::contains("rustup update"))
        .stderr(predicate::str::contains("crashed unexpectedly").not());

    assert_eq!(logged_clippy_call(&log, ""), None);
}

/// An old clippy refuses `--fix` before oxlint or clippy edits a file.
#[cfg(unix)]
#[test]
fn outdated_clippy_refuses_fix_before_editing() {
    let ts_source = "export const a = 1;\n";
    let rs_source = "pub fn one() -> u8 {\n    1\n}\n";
    let krate = mixed_ts_rust_fixture(ts_source, rs_source);
    let (_oxlint_bin, oxlint_log, oxlint_path) = oxlint_shim();
    let (cargo_bin, cargo_log, _cargo_path) = cargo_shim("clippy 0.1.73 (cc66ad468 2023-10-03)");

    common::comply()
        .env(
            "PATH",
            format!("{}:{oxlint_path}", cargo_bin.path().display()),
        )
        .arg("--fix")
        .arg(krate.path())
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("too old"))
        .stderr(predicate::str::contains("rustup update"));

    let oxlint_argv = std::fs::read_to_string(&oxlint_log).unwrap_or_default();
    assert!(
        !oxlint_argv.lines().any(|l| l.starts_with("--fix ")),
        "{oxlint_argv}"
    );
    assert_eq!(logged_clippy_call(&cargo_log, "--fix"), None);
    let read = |rel: &str| std::fs::read_to_string(krate.path().join(rel)).unwrap();
    assert_eq!(read("app.ts"), ts_source);
    assert_eq!(read("src/lib.rs"), rs_source);
}

#[cfg(unix)]
#[test]
fn clippy_fix_runs_with_keep_going() {
    let krate = one_crate_fixture();
    let (_bin, log, path) = cargo_shim("clippy 0.1.96 (ac68faa20c 2026-05-25)");

    common::comply()
        .env("PATH", path)
        .arg("--fix")
        .arg(krate.path())
        .assert()
        .stderr(predicate::str::contains("crashed unexpectedly").not());

    let clippy = logged_clippy_call(&log, "--fix").expect("no cargo clippy --fix call");
    assert!(clippy.contains(" --keep-going "), "{clippy}");
}

/// With both clippy and cargo-shear missing, the clippy error wins.
#[cfg(unix)]
#[test]
fn missing_clippy_and_shear_reports_clippy() {
    let krate = one_crate_fixture();
    let (_bin, _log, path) = path_shim(
        "cargo",
        "case \" $* \" in *' clippy --version '*|*' shear --version '*) exit 1;; esac\n",
    );

    common::comply()
        .env("PATH", path)
        .arg(krate.path())
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("rustup component add clippy"))
        .stderr(predicate::str::contains("cargo-shear").not());
}

/// A `cargo` whose `shear` reports `cfg-if` unused in `Cargo.toml`.
/// Each call but a probe appends its argv to `argv.log`.
/// `probe_exit` is the exit status of the `--version` probes.
#[cfg(unix)]
fn shear_reporting_cargo(probe_exit: u8) -> (TempDir, std::path::PathBuf, String) {
    path_shim(
        "cargo",
        &format!(
            "case \" $* \" in *' --version '*) echo 'clippy 0.1.96'; exit {probe_exit};; esac\n\
             echo \"$*\" >> \"$(dirname \"$0\")/argv.log\"\n\
             if [ \"$1\" = shear ]; then echo '{{\"findings\":[{{\"code\":\"shear/unused_dependency\",\
             \"message\":\"unused dependency `cfg-if`\",\"file\":\"Cargo.toml\",\
             \"location\":{{\"offset\":0,\"length\":1}}}}]}}'; fi\n"
        ),
    )
}

/// The cargo subcommands logged by [`shear_reporting_cargo`].
fn cargo_subcommands(log: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
        .collect()
}

/// A git repository holding `one_crate_fixture`, then a commit adding
/// `cfg-if` to its manifest and nothing else.
#[cfg(unix)]
fn crate_with_manifest_only_commit() -> TempDir {
    let krate = one_crate_fixture();
    common::git_init(krate.path());
    common::git_commit_all(krate.path(), "init");
    let manifest = krate.path().join("Cargo.toml");
    let mut content = std::fs::read_to_string(&manifest).unwrap();
    content.push_str("\n[dependencies]\ncfg-if = \"1\"\n");
    std::fs::write(&manifest, content).unwrap();
    common::git_commit_all(krate.path(), "add cfg-if");
    krate
}

/// A commit that only adds a dependency runs cargo-shear, which reports it.
/// clippy reports only on `.rs` spans, so it does not run.
#[cfg(unix)]
#[test]
fn manifest_only_range_runs_cargo_shear_and_not_clippy() {
    let krate = crate_with_manifest_only_commit();
    let (_bin, log, path) = shear_reporting_cargo(0);

    common::comply()
        .env("PATH", path)
        .current_dir(krate.path())
        .args(["--range", "HEAD~1", "HEAD"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("rust-unused-dep"));

    assert_eq!(cargo_subcommands(&log), ["shear"]);
}

/// A manifest-only range never needs clippy, so a missing one does not
/// refuse it.
#[cfg(unix)]
#[test]
fn manifest_only_range_runs_without_clippy() {
    let krate = crate_with_manifest_only_commit();
    let (_bin, _log, path) = path_shim(
        "cargo",
        "case \" $* \" in *' clippy --version '*) exit 1;; *' --version '*) exit 0;; esac\n",
    );

    common::comply()
        .env("PATH", path)
        .current_dir(krate.path())
        .args(["--range", "HEAD~1", "HEAD"])
        .assert()
        .stderr(predicate::str::contains("rustup component add clippy").not())
        .code(predicate::in_iter([0, 1]));
}

/// A manifest whose crate has no discoverable Rust source: a template, or a
/// `.complyignore`d `src/`. A full scan never shears it, and a range touching
/// it does not either, even without cargo-shear installed.
#[cfg(unix)]
#[test]
fn manifest_without_discovered_rust_source_is_never_sheared() {
    for complyignored_src in [false, true] {
        let krate = TempDir::new().unwrap();
        let root = krate.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"template\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(root.join("settings.json"), "{}\n").unwrap();
        if complyignored_src {
            std::fs::create_dir(root.join("src")).unwrap();
            std::fs::write(root.join("src/lib.rs"), "pub fn one() -> u8 {\n    1\n}\n").unwrap();
            std::fs::write(root.join(".complyignore"), "src/\n").unwrap();
        }
        common::git_init(root);
        common::git_commit_all(root, "init");
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"template\"\nversion = \"0.1.0\"\n\n[dependencies]\ncfg-if = \"1\"\n",
        )
        .unwrap();
        common::git_commit_all(root, "add cfg-if");
        // Every probe fails: a spawned backend would refuse the run.
        let (_bin, log, path) = shear_reporting_cargo(1);

        for args in [&["--range", "HEAD~1", "HEAD"][..], &["."][..]] {
            common::comply()
                .env("PATH", &path)
                .current_dir(root)
                .args(args)
                .assert()
                .stdout(predicate::str::contains("rust-unused-dep").not())
                .code(predicate::in_iter([0, 1]));
        }
        assert!(cargo_subcommands(&log).is_empty(), "complyignored src: {complyignored_src}");
    }
}

/// A git repository holding `one_crate_fixture` plus `src/legacy.rs`, the
/// only user of `cfg-if`.
#[cfg(unix)]
fn crate_with_a_deletable_dependency_user() -> TempDir {
    let krate = one_crate_fixture();
    let root = krate.path();
    let manifest = root.join("Cargo.toml");
    let mut content = std::fs::read_to_string(&manifest).unwrap();
    content.push_str("\n[dependencies]\ncfg-if = \"1\"\n");
    std::fs::write(&manifest, content).unwrap();
    std::fs::write(root.join("src/legacy.rs"), "cfg_if::cfg_if! {}\n").unwrap();
    common::git_init(root);
    common::git_commit_all(root, "init");
    krate
}

/// Each git scan mode sees a commit or a change that only deletes the last
/// user of a dependency, and cargo-shear reports it. Nothing is linted, so
/// the project is not walked: an unreadable directory, which fails a walk,
/// does not fail the run.
#[cfg(unix)]
#[test]
fn deletion_only_change_runs_cargo_shear_in_every_git_mode() {
    use std::os::unix::fs::PermissionsExt;
    let (_bin, log, path) = shear_reporting_cargo(0);
    let modes: [(&str, &[&str]); 5] = [
        ("staged", &["--staged"]),
        ("working-tree", &["--working-tree"]),
        ("last-commit", &["--last-commit"]),
        ("range", &["--range", "HEAD~1", "HEAD"]),
        ("commit", &["--commit", "HEAD"]),
    ];
    for (mode, args) in modes {
        let krate = crate_with_a_deletable_dependency_user();
        let root = krate.path();
        let mut cwd = root.to_path_buf();
        match mode {
            "staged" => common::git(root, &["rm", "-q", "src/legacy.rs"]),
            "working-tree" => std::fs::remove_file(root.join("src/legacy.rs")).unwrap(),
            _ => {
                common::git(root, &["rm", "-q", "src/legacy.rs"]);
                common::git(root, &["commit", "-qm", "drop legacy"]);
                // `git show` lists paths from the repository root.
                cwd = root.join("src");
            }
        }
        let _ = std::fs::remove_file(&log);
        let locked = root.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let assert = common::comply()
            .env("PATH", &path)
            .current_dir(&cwd)
            .args(args)
            .assert();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert
            .code(1)
            .stdout(predicate::str::contains("rust-unused-dep"));
        assert_eq!(cargo_subcommands(&log), ["shear"], "{mode}");
    }
}

/// `--diff-only` keeps only findings on changed lines. A shear finding on an
/// unchanged manifest line is dropped whether or not the commit also edits a
/// `.rs` file, and reported in both cases without `--diff-only`.
#[cfg(unix)]
#[test]
fn deletion_only_shear_finding_follows_diff_only_like_a_mixed_commit() {
    let (_bin, _log, path) = shear_reporting_cargo(0);
    for also_edits_rust in [false, true] {
        let krate = crate_with_a_deletable_dependency_user();
        let root = krate.path();
        common::git(root, &["rm", "-q", "src/legacy.rs"]);
        if also_edits_rust {
            std::fs::write(root.join("src/lib.rs"), "pub fn one() -> u8 {\n    2\n}\n").unwrap();
        }
        common::git_commit_all(root, "drop legacy");

        let run = |diff_only: bool| {
            let mut command = common::comply();
            command
                .env("PATH", &path)
                .current_dir(root)
                .args(["--range", "HEAD~1", "HEAD", "--json"]);
            if diff_only {
                command.arg("--diff-only");
            }
            String::from_utf8(command.output().unwrap().stdout).unwrap()
        };
        assert!(run(false).contains("rust-unused-dep"), "also edits rust: {also_edits_rust}");
        assert!(!run(true).contains("rust-unused-dep"), "also edits rust: {also_edits_rust}");
    }
}

/// `one_crate_fixture` plus a TS file, `app.ts`, next to `Cargo.toml`.
#[cfg(unix)]
fn mixed_ts_rust_fixture(ts_source: &str, rs_source: &str) -> TempDir {
    let krate = one_crate_fixture();
    std::fs::write(krate.path().join("app.ts"), ts_source).unwrap();
    std::fs::write(krate.path().join("src/lib.rs"), rs_source).unwrap();
    krate
}

/// A missing oxlint wins over a failed clippy probe.
#[cfg(unix)]
#[test]
fn missing_oxlint_is_reported_before_missing_clippy() {
    let krate = mixed_ts_rust_fixture("export const a = 1;\n", "pub fn one() -> u8 {\n    1\n}\n");
    let (bin, _log, _path) = path_shim(
        "cargo",
        "case \" $* \" in *' clippy --version '*) exit 1;; *' --version '*) echo 'cargo 1.90.0'; exit 0;; esac\n",
    );

    // Only the shim dir: no oxlint anywhere on PATH.
    common::comply()
        .env("PATH", bin.path())
        .arg(krate.path())
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("npm install -g oxlint"))
        .stderr(predicate::str::contains("rustup component add clippy").not());
}

/// A Rust-only scan never needs oxlint.
#[cfg(unix)]
#[test]
fn rust_only_scan_runs_without_oxlint() {
    let krate = one_crate_fixture();
    let (bin, _log, _path) = path_shim(
        "cargo",
        "case \" $* \" in *' --version '*) echo 'cargo 1.90.0'; exit 0;; esac\n",
    );

    // Only the shim dir: no oxlint anywhere on PATH.
    common::comply()
        .env("PATH", bin.path())
        .arg(krate.path())
        .assert()
        .code(predicate::ne(2))
        .stderr(predicate::str::contains("oxlint").not());
}

/// Within a file, diagnostics follow backend order.
/// oxlint precedes the TS engine.
/// clippy precedes the Rust engine.
#[cfg(unix)]
#[test]
fn mixed_scan_orders_diagnostics_by_backend() {
    let krate = mixed_ts_rust_fixture(
        "export function show(value: any) {\n  console.log(value);\n  return value == 1;\n}\n",
        "pub fn show(value: u8) {\n    println!(\"{}\", value);\n}\n",
    );
    // clippy reports canonical paths.
    // The output groups a file's findings by reported path.
    let root = krate.path().canonicalize().unwrap();
    let (_oxlint_bin, _oxlint_log, oxlint_path) = path_shim(
        "oxlint",
        &format!(
            "[ \"$1\" = --version ] && {{ echo 'Version: 1.98.0'; exit 0; }}\n\
             echo '{{\"diagnostics\":[{{\"message\":\"debugger\",\"code\":\"eslint(no-debugger)\",\
             \"filename\":\"{}\",\"labels\":[{{\"span\":{{\"line\":1,\"column\":1}}}}]}}]}}'\n",
            root.join("app.ts").display()
        ),
    );
    let (cargo_bin, _cargo_log, _cargo_path) = path_shim(
        "cargo",
        "case \" $* \" in *' --version '*) echo 'cargo 1.90.0'; exit 0;; esac\n\
         case \" $* \" in *' clippy '*) echo '{\"reason\":\"compiler-message\",\"message\":{\"message\":\"needless borrow\",\
         \"code\":{\"code\":\"clippy::needless_borrow\"},\"level\":\"warning\",\
         \"spans\":[{\"file_name\":\"src/lib.rs\",\"line_start\":1,\"column_start\":1,\"is_primary\":true}]}}';; esac\n",
    );

    let output = common::comply()
        .env("PATH", format!("{}:{oxlint_path}", cargo_bin.path().display()))
        .arg("--json")
        .arg(&root)
        .output()
        .unwrap();

    let diagnostics: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)));
    let rules_in = |file: &str| -> Vec<&str> {
        diagnostics
            .iter()
            .filter(|d| d["path"].as_str().unwrap().ends_with(file))
            .map(|d| d["ruleId"].as_str().unwrap())
            .collect()
    };
    // The ESM oxlint group reports the code unmapped.
    let backend_first = |rules: &[&str], is_backend: fn(&str) -> bool| {
        let backend_count = rules.iter().filter(|rule| is_backend(rule)).count();
        assert!(backend_count > 0, "no backend finding: {rules:?}");
        assert!(backend_count < rules.len(), "no engine finding: {rules:?}");
        assert!(rules[..backend_count].iter().all(|rule| is_backend(rule)), "{rules:?}");
    };
    backend_first(&rules_in("app.ts"), |rule| rule.ends_with("no-debugger"));
    backend_first(&rules_in("lib.rs"), |rule| rule.starts_with("clippy::"));
}

/// A TS project linking a local `tsrs-lint` 7.1.0.
#[cfg(unix)]
fn ts_project_with_local_tsrs() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("tsconfig.json"), r#"{"include":["src"]}"#).unwrap();
    std::fs::write(root.join("src/index.ts"), "export const answer = 42;\n").unwrap();
    common::install_local_backend(root, "tsrs", "7.1.0", "tsrs-lint");
    dir
}

/// A `PATH` dir linking the host's `node` and `git`, and nothing else: no
/// host npm, oxlint or tsrs leaks into a hermetic run.
#[cfg(unix)]
fn host_tools_dir() -> TempDir {
    let dir = TempDir::new().unwrap();
    for tool in ["node", "git"] {
        let host = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|path_dir| path_dir.join(tool))
            .find(|bin| bin.is_file())
            .unwrap_or_else(|| panic!("the test needs {tool} on PATH"));
        std::os::unix::fs::symlink(host, dir.path().join(tool)).unwrap();
    }
    dir
}

/// A fake `npm` whose install copies a fake tsrs into `--prefix`.
/// Each call appends a line to `calls.log`; the checker logs to `checker.log`.
#[cfg(unix)]
struct FakeNpm {
    dir: TempDir,
}

#[cfg(unix)]
impl FakeNpm {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let template = root.join("template");
        fake_tsrs(&template, &root.join("checker.log"));
        let npm = root.join("bin/npm");
        std::fs::create_dir_all(npm.parent().unwrap()).unwrap();
        std::fs::write(
            &npm,
            format!(
                "#!/bin/sh\n\
                 echo \"$*\" >> '{calls}'\n\
                 prefix=\n\
                 while [ $# -gt 0 ]; do [ \"$1\" = --prefix ] && prefix=\"$2\"; shift; done\n\
                 /bin/cp -RP '{template}/node_modules' \"$prefix/\"\n",
                calls = root.join("calls.log").display(),
                template = template.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&npm, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        Self { dir }
    }

    fn bin_dir(&self) -> std::path::PathBuf {
        self.dir.path().join("bin")
    }

    fn calls(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("calls.log")).map_or(0, |log| log.lines().count())
    }

    /// The checker's logged calls of `kind`, paths relative to `root`.
    fn checked(&self, kind: &str, root: &std::path::Path) -> Vec<String> {
        let root = format!("{}/", root.canonicalize().unwrap().display());
        let mut calls: Vec<String> = std::fs::read_to_string(self.dir.path().join("checker.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.strip_prefix(&format!("{kind} ")))
            .map(|path| path.replace(&root, ""))
            .collect();
        calls.sort();
        calls.dedup();
        calls
    }
}

/// A host with no tsrs anywhere: a fake oxlint, `node`, `git`, a global
/// `tsgolint` comply must ignore, then `extra` dirs. Its own user cache.
#[cfg(unix)]
struct BareHost {
    oxlint: TempDir,
    tools: TempDir,
    tsgolint: TempDir,
    cache: TempDir,
}

#[cfg(unix)]
impl BareHost {
    fn new() -> Self {
        let tsgolint = TempDir::new().unwrap();
        common::install_local_backend(tsgolint.path(), "oxlint-tsgolint", "0.21.1", "tsgolint");
        Self {
            oxlint: common::fake_oxlint_dir(),
            tools: host_tools_dir(),
            tsgolint,
            cache: TempDir::new().unwrap(),
        }
    }

    /// `comply` on this host, with `npm` on its `PATH` when given.
    fn comply(&self, npm: Option<&FakeNpm>) -> assert_cmd::Command {
        let mut dirs = vec![
            self.oxlint.path().to_path_buf(),
            self.tools.path().to_path_buf(),
            self.tsgolint.path().join("node_modules/.bin"),
        ];
        dirs.extend(npm.map(FakeNpm::bin_dir));
        let mut command = common::comply();
        command
            .env("PATH", std::env::join_paths(dirs).unwrap())
            .env("XDG_CACHE_HOME", self.cache.path());
        command
    }

    fn managed_lint_bin(&self) -> std::path::PathBuf {
        self.cache.path().join("comply/tsrs/7.1.0/node_modules/.bin/tsrs-lint")
    }

    fn handoffs(&self) -> String {
        std::fs::read_to_string(self.oxlint.path().join("handoff.txt")).unwrap_or_default()
    }
}

/// A monorepo whose `e2e` package has only TypeScript 5, as natalia-v3's did,
/// and whose `app` package nothing in the range touches.
/// `is_typescript_broken` makes `e2e/node_modules/typescript` a dangling link.
#[cfg(unix)]
fn monorepo_with_a_typescript_5_package(is_typescript_broken: bool) -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let write = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(".gitignore", "node_modules/\n");
    write("app/tsconfig.json", r#"{"files":["src/app.ts"]}"#);
    write("app/src/app.ts", ANSWER);
    write("e2e/tsconfig.json", r#"{"files":["tests/actions.ts"]}"#);
    write("e2e/tests/actions.ts", ANSWER);
    if is_typescript_broken {
        std::fs::create_dir_all(root.join("e2e/node_modules")).unwrap();
        std::os::unix::fs::symlink(
            "../../deleted-worktree/typescript",
            root.join("e2e/node_modules/typescript"),
        )
        .unwrap();
    } else {
        write(
            "e2e/node_modules/typescript/package.json",
            r#"{"name":"typescript","version":"5.9.3","main":"lib/typescript.js"}"#,
        );
        write("e2e/node_modules/typescript/lib/typescript.js", "module.exports = {};\n");
    }
    common::git_init(root);
    common::git_commit_all(root, "init");
    dir
}

/// A partial scan touching only a package without TypeScript 7 lints with the
/// tsrs comply installs, like the full scan does. It used to exit 2 with zero
/// diagnostics: the sidecar looked for a checker in that package alone.
#[cfg(unix)]
#[test]
fn range_on_a_package_without_typescript_7_lints_with_tsrs() {
    for (is_typescript_broken, mode) in [(false, "range"), (true, "range"), (false, "staged")] {
        let host = BareHost::new();
        let npm = FakeNpm::new();
        let repo = monorepo_with_a_typescript_5_package(is_typescript_broken);
        let root = repo.path();
        let edited = format!("{ANSWER}export const other = (y: string | null) => y ?? null;\n");
        std::fs::write(root.join("e2e/tests/actions.ts"), edited).unwrap();
        let args: &[&str] = if mode == "range" {
            common::git_commit_all(root, "edit e2e");
            &["--range", "HEAD~1", "HEAD", "--json"]
        } else {
            common::git(root, &["add", "-A"]);
            &["--staged", "--json"]
        };
        let case = format!("{mode}, broken typescript: {is_typescript_broken}");

        for _ in 0..2 {
            let out = host.comply(Some(&npm)).current_dir(root).args(args).output().unwrap();
            assert!(
                matches!(out.status.code(), Some(0 | 1)),
                "{case}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
            assert!(parsed.is_array(), "{case}");
        }

        assert_eq!(npm.checked("open", root), ["e2e/tsconfig.json"], "{case}");
        assert_eq!(npm.checked("source", root), ["e2e/tests/actions.ts"], "{case}");
        let handoffs = host.handoffs();
        assert!(!handoffs.is_empty(), "{case}: no type-aware oxlint call");
        for line in handoffs.lines() {
            assert_eq!(std::path::Path::new(line), host.managed_lint_bin(), "{case}");
        }
        assert_eq!(npm.calls(), 1, "{case}: later runs reuse the install");
    }
}

/// The install notice goes to stderr on the first run only; `--json` stays
/// clean.
#[cfg(unix)]
#[test]
fn first_run_install_notice_is_on_stderr_not_in_json() {
    let host = BareHost::new();
    let npm = FakeNpm::new();
    let project = TempDir::new().unwrap();
    std::fs::write(project.path().join("tsconfig.json"), r#"{"files":["a.ts"]}"#).unwrap();
    std::fs::write(project.path().join("a.ts"), ANSWER).unwrap();
    let notice = "comply: installing tsrs 7.1.0 (type-aware checker) into";

    for expected_notices in [1, 0] {
        let out = host
            .comply(Some(&npm))
            .current_dir(project.path())
            .arg("--json")
            .output()
            .unwrap();
        assert!(matches!(out.status.code(), Some(0 | 1)), "{out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is JSON");
        assert!(parsed.is_array(), "{stdout}");
        assert!(!stdout.contains("tsrs"), "{stdout}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(stderr.matches(notice).count(), expected_notices, "{stderr}");
    }
    assert_eq!(npm.calls(), 1);
}

/// No tsrs and no npm to install it: exit 2 with the tsrs remedy, even with
/// a tsgolint on `PATH`. Without oxlint either, oxlint is reported first.
#[cfg(unix)]
#[test]
fn no_npm_and_no_tsrs_exits_2_with_the_tsrs_remedy() {
    let host = BareHost::new();
    let project = ts_project_with_local_tsrs();
    std::fs::remove_dir_all(project.path().join("node_modules")).unwrap();

    host.comply(None)
        .arg(project.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("npm was not found"))
        .stderr(predicate::str::contains("npm install -g tsrs@7.1.0"))
        .stderr(predicate::str::contains("crashed unexpectedly").not());

    std::fs::remove_file(host.oxlint.path().join("oxlint")).unwrap();
    host.comply(None)
        .arg(project.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("npm install -g oxlint"))
        .stderr(predicate::str::contains("tsrs").not());
}

#[cfg(unix)]
#[test]
fn type_aware_batch_receives_the_resolved_backend_issue_8699() {
    let oxlint = common::fake_oxlint_dir();
    let project = ts_project_with_local_tsrs();

    // Exit code unchecked: the sidecar may fail afterwards.
    common::comply()
        .env("PATH", common::path_with(&oxlint))
        .arg(project.path())
        .output()
        .unwrap();

    let handoff = std::fs::read_to_string(oxlint.path().join("handoff.txt")).unwrap();
    assert!(!handoff.is_empty(), "no type-aware oxlint call");
    for line in handoff.lines() {
        assert!(line.ends_with("node_modules/.bin/tsrs-lint"), "{line}");
    }
}

/// Installs a fake tsrs 7.1.0 in `root`: its `tsrs-lint` and `tsrs` bins and
/// a fake checker API.
///
/// A file mentioning `interface` declares its `name: type` pairs.
/// `log` lines: `parse`, `open`, `default`, `source` or `type`, then a path.
#[cfg(unix)]
fn fake_tsrs(root: &std::path::Path, log: &std::path::Path) {
    common::install_local_backend(root, "tsrs", "7.1.0", "tsrs-lint");
    let package_dir = root.join("node_modules/tsrs");
    let tsrs_bin = package_dir.join("bin/tsrs");
    std::fs::write(&tsrs_bin, "#!/bin/sh\necho 'Version 7.1.2 (tsrs 7.1.0)'\n").unwrap();
    std::fs::set_permissions(&tsrs_bin, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .unwrap();
    std::os::unix::fs::symlink("../tsrs/bin/tsrs", root.join("node_modules/.bin/tsrs")).unwrap();
    std::fs::write(
        package_dir.join("package.json"),
        r#"{"name":"tsrs","version":"7.1.0","type":"module","exports":{"./package.json":"./package.json","./sync":"./sync.js","./ast":"./ast.js"}}"#,
    )
    .unwrap();
    std::fs::write(
        package_dir.join("ast.js"),
        "export const SyntaxKind = new Proxy({}, {\n\
           get: (_, kind) => (kind === 'InterfaceDeclaration' ? 1 : -2),\n\
         });\n\
         export const computeLineStarts = () => [0];\n\
         export const getTokenPosOfNode = () => 0;\n",
    )
    .unwrap();
    std::fs::write(
        package_dir.join("sync.js"),
        format!(
            "import fs from 'node:fs';\n\
             import path from 'node:path';\n\
             const log = (line) => fs.appendFileSync({log:?}, line + '\\n');\n\
             export const TypeFlags = new Proxy({{}}, {{ get: () => 0 }});\n\
             function sourceFile(file) {{\n\
               const text = fs.readFileSync(file, 'utf8');\n\
               const props = [...text.matchAll(/(\\w+): (\\w+)/g)].map(([, name, type]) => ({{ name, type, file }}));\n\
               const declaration = {{ kind: 1, name: {{ props, end: 0 }}, end: 0, forEachChild() {{}} }};\n\
               const forEachChild = (visit) => text.includes('interface') && visit(declaration);\n\
               return {{ kind: -1, end: text.length, forEachChild }};\n\
             }}\n\
             const checker = {{\n\
               getSymbolAtLocation: (name) => name.props && {{ props: name.props }},\n\
               getDeclaredTypeOfSymbol: (symbol) => symbol,\n\
               getPropertiesOfType: (type) => type.props,\n\
               getTypeOfSymbol: (prop) => prop,\n\
               typeToString(prop) {{\n\
                 log('type ' + prop.file);\n\
                 return prop.type;\n\
               }},\n\
               getTypeAtLocation: () => ({{ flags: 0 }}),\n\
             }};\n\
             function read(config) {{\n\
               const json = JSON.parse(fs.readFileSync(config, 'utf8'));\n\
               const resolve = (list) => (list ?? []).map((f) => path.join(path.dirname(config), f));\n\
               return {{ fileNames: resolve(json.files), imports: resolve(json.imports) }};\n\
             }}\n\
             function project(config) {{\n\
               const {{ fileNames, imports }} = read(config);\n\
               const reached = new Set([...fileNames, ...imports]);\n\
               const getSourceFile = (file) => {{\n\
                 if (!reached.has(file)) return undefined;\n\
                 log('source ' + file);\n\
                 return sourceFile(file);\n\
               }};\n\
               return {{ configFileName: config, program: {{ getSourceFile }}, checker }};\n\
             }}\n\
             const opened = [];\n\
             function snapshot(configs) {{\n\
               for (const config of configs) {{\n\
                 log('open ' + config);\n\
                 opened.push(config);\n\
               }}\n\
               const projects = opened.map(project);\n\
               return {{\n\
                 getProjects: () => projects,\n\
                 getDefaultProjectForFile(file) {{\n\
                   log('default ' + file);\n\
                   return projects[0];\n\
                 }},\n\
                 update: ({{ openProjects }}) => snapshot(openProjects),\n\
               }};\n\
             }}\n\
             export class API {{\n\
               parseConfigFile(config) {{\n\
                 log('parse ' + config);\n\
                 return {{ fileNames: read(config).fileNames }};\n\
               }}\n\
               createSnapshot({{ openProjects }}) {{ return snapshot(openProjects); }}\n\
             }}\n"
        ),
    )
    .unwrap();
}

/// A TS project holding the files `(relative path, content)`.
/// It has the fake oxlint and a local fake tsrs.
#[cfg(unix)]
struct FakeTypeAwareProject {
    dir: TempDir,
    oxlint: TempDir,
    log: std::path::PathBuf,
}

#[cfg(unix)]
impl FakeTypeAwareProject {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = TempDir::new().unwrap();
        for (rel, content) in files {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let log = dir.path().canonicalize().unwrap().join("checker.log");
        fake_tsrs(dir.path(), &log);
        Self {
            dir,
            oxlint: common::fake_oxlint_dir(),
            log,
        }
    }

    /// Run comply from the project root with `args`; exit 2 fails the test.
    fn run(&self, args: &[&str]) -> std::process::Output {
        let output = common::comply()
            .env("PATH", common::path_with(&self.oxlint))
            .current_dir(self.dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            matches!(output.status.code(), Some(0 | 1)),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    /// The logged calls of `kind`, paths relative to the project root.
    fn calls(&self, kind: &str) -> Vec<String> {
        let root = format!("{}/", self.dir.path().canonicalize().unwrap().display());
        let mut calls: Vec<String> = std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.strip_prefix(&format!("{kind} ")))
            .map(|path| path.replace(&root, ""))
            .collect();
        calls.sort();
        calls.dedup();
        calls
    }
}

/// A `??`: syntax the sidecar checks, so the probe keeps the file.
const ANSWER: &str = "export const answer = (x: number | null) => x ?? null;\n";
/// No syntax any sidecar rule inspects: the probe drops the file.
const PLAIN: &str = "export const answer = 42;\n";

/// Each package's file is checked in its own package's program, and a file
/// without a tsconfig above it does not switch the phase off.
#[cfg(unix)]
#[test]
fn sidecar_checks_every_package_of_a_monorepo() {
    let project = FakeTypeAwareProject::new(&[
        ("aaa/loose.ts", ANSWER),
        ("packages/a/tsconfig.json", r#"{"files":["src/a.ts"]}"#),
        ("packages/a/src/a.ts", ANSWER),
        ("packages/b/tsconfig.json", r#"{"files":["src/b.ts"]}"#),
        ("packages/b/src/b.ts", ANSWER),
    ]);

    let output = project.run(&["."]);

    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("no tsconfig.json found"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        project.calls("source"),
        ["packages/a/src/a.ts", "packages/b/src/b.ts"]
    );
    assert!(project.calls("default").is_empty());
    let log = std::fs::read_to_string(&project.log).unwrap();
    let opens = log.lines().filter(|line| line.starts_with("open ")).count();
    assert_eq!(opens, 2, "each package's config opens once: {log}");
}

/// A solution-style config lists no file: the referenced config that lists
/// the file checks it.
#[cfg(unix)]
#[test]
fn sidecar_follows_a_solution_config_to_the_config_listing_the_file() {
    let project = FakeTypeAwareProject::new(&[
        (
            "tsconfig.json",
            r#"{"files":[],"references":[{"path":"./tsconfig.app.json"}]}"#,
        ),
        ("tsconfig.app.json", r#"{"files":["src/m.ts"]}"#),
        ("src/m.ts", ANSWER),
    ]);

    project.run(&["."]);

    assert_eq!(project.calls("source"), ["src/m.ts"]);
    assert_eq!(project.calls("open"), ["tsconfig.app.json"]);
}

/// A file with no tsconfig above it is checked by the program of a config
/// that lists it, or else of an open program that imports it.
#[cfg(unix)]
#[test]
fn sidecar_checks_a_file_without_tsconfig_through_a_sibling_program() {
    for app_config in [
        r#"{"files":["main.ts","../shared/x.ts"]}"#,
        r#"{"files":["main.ts"],"imports":["../shared/x.ts"]}"#,
    ] {
        let project = FakeTypeAwareProject::new(&[
            ("app/tsconfig.json", app_config),
            ("app/main.ts", ANSWER),
            ("shared/x.ts", ANSWER),
        ]);

        project.run(&["."]);

        assert_eq!(
            project.calls("source"),
            ["app/main.ts", "shared/x.ts"],
            "{app_config}"
        );
    }
}

/// A range over one package opens that package's program only.
#[cfg(unix)]
#[test]
fn sidecar_opens_only_the_changed_package_in_a_range() {
    let project = FakeTypeAwareProject::new(&[
        (".gitignore", "node_modules/\nchecker.log\n"),
        (
            "tsconfig.json",
            r#"{"files":[],"references":[{"path":"packages/a"},{"path":"packages/b"}]}"#,
        ),
        ("packages/a/tsconfig.json", r#"{"files":["src/a.ts"]}"#),
        ("packages/a/src/a.ts", ANSWER),
        ("packages/b/tsconfig.json", r#"{"files":["src/b.ts"]}"#),
        ("packages/b/src/b.ts", ANSWER),
    ]);
    let root = project.dir.path();
    common::git_init(root);
    common::git_commit_all(root, "init");
    std::fs::write(
        root.join("packages/a/src/a.ts"),
        "export const answer = (x: string | null) => x ?? null;\n",
    )
    .unwrap();
    common::git_commit_all(root, "edit a");

    project.run(&["--range", "HEAD~1", "HEAD"]);

    assert_eq!(project.calls("open"), ["packages/a/tsconfig.json"]);
    assert_eq!(project.calls("source"), ["packages/a/src/a.ts"]);
}

/// Only the files holding syntax a sidecar rule inspects are checked.
#[cfg(unix)]
#[test]
fn sidecar_checks_only_files_with_rule_syntax() {
    let project = FakeTypeAwareProject::new(&[
        ("tsconfig.json", r#"{"files":["src/a.ts","src/b.ts"]}"#),
        ("src/a.ts", ANSWER),
        ("src/b.ts", PLAIN),
    ]);

    project.run(&["."]);

    assert_eq!(project.calls("source"), ["src/a.ts"]);
}

/// Without any file to check, no config is parsed and no program is opened.
#[cfg(unix)]
#[test]
fn sidecar_opens_no_program_when_no_file_has_rule_syntax() {
    let project = FakeTypeAwareProject::new(&[
        ("tsconfig.json", r#"{"files":["src/a.ts"]}"#),
        ("src/a.ts", PLAIN),
    ]);

    project.run(&["."]);

    assert!(project.calls("parse").is_empty());
    assert!(project.calls("open").is_empty());
}

/// A checked file reached only through imports is still found when the file
/// whose program imports it was dropped.
#[cfg(unix)]
#[test]
fn sidecar_opens_the_program_of_a_dropped_file_for_an_imported_one() {
    let project = FakeTypeAwareProject::new(&[
        ("app/tsconfig.json", r#"{"files":["main.ts"],"imports":["../shared/x.ts"]}"#),
        ("app/main.ts", PLAIN),
        ("shared/x.ts", ANSWER),
    ]);

    project.run(&["."]);

    assert_eq!(project.calls("open"), ["app/tsconfig.json"]);
    assert!(
        project.calls("source").contains(&"shared/x.ts".to_owned()),
        "{:?}",
        project.calls("source")
    );
}

/// A git project whose last commit holds `src/user.ts` (a four-property
/// interface), `src/helpers.ts` (no type) and `committed`, with `staged`
/// then staged.
#[cfg(unix)]
fn project_staging(committed: &[(&str, &str)], staged: &[(&str, &str)]) -> FakeTypeAwareProject {
    let project = FakeTypeAwareProject::new(&[
        (".gitignore", "node_modules/\nchecker.log\n"),
        ("tsconfig.json", r#"{"files":["src/user.ts","src/helpers.ts","src/person.ts",
            "src/renamed.ts","src/retyped.ts","src/util.ts"]}"#),
        (
            "src/user.ts",
            "export interface User { id: number; name: string; email: string; age: number }\n",
        ),
        ("src/helpers.ts", ANSWER),
    ]);
    let root = project.dir.path();
    for (rel, content) in committed {
        std::fs::write(root.join(rel), content).unwrap();
    }
    common::git_init(root);
    common::git_commit_all(root, "init");
    for (rel, content) in staged {
        std::fs::write(root.join(rel), content).unwrap();
    }
    common::git(root, &["add", "-A"]);
    project
}

/// The `no-duplicate-type-definition` paths of a `--json` run.
fn duplicate_type_paths(output: &std::process::Output) -> Vec<String> {
    let diagnostics: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    diagnostics
        .iter()
        .filter(|d| d["ruleId"] == "no-duplicate-type-definition")
        .map(|d| d["path"].as_str().unwrap().to_owned())
        .collect()
}

/// The R5a project: the staged `src/person.ts` copies `src/user.ts`.
/// One committed interface differs in names, one in types.
#[cfg(unix)]
fn project_staging_a_type_copy() -> FakeTypeAwareProject {
    project_staging(
        &[
            (
                "src/renamed.ts",
                "export interface Renamed { a: number; b: string; c: string; d: number }\n",
            ),
            (
                "src/retyped.ts",
                "export interface Retyped { id: string; name: string; email: string; age: number }\n",
            ),
        ],
        &[(
            "src/person.ts",
            "export interface Person { id: number; name: string; email: string; age: number }\n",
        )],
    )
}

/// A staged copy of an unchanged type is reported, on the staged file only.
/// An unchanged file declaring no type is never read.
/// Nor is one whose own names cannot resolve to the staged type's.
#[cfg(unix)]
#[test]
fn staged_type_copy_of_an_unchanged_type_is_reported() {
    let project = project_staging_a_type_copy();

    let output = project.run(&["--staged", "--json"]);

    assert_eq!(duplicate_type_paths(&output), ["src/person.ts"]);
    assert_eq!(
        project.calls("source"),
        ["src/person.ts", "src/retyped.ts", "src/user.ts"]
    );
    assert_eq!(
        project.calls("type"),
        ["src/person.ts", "src/retyped.ts", "src/user.ts"]
    );
}

/// A committed range compares its types against the unchanged ones too.
#[cfg(unix)]
#[test]
fn range_type_copy_of_an_unchanged_type_is_reported() {
    let project = project_staging_a_type_copy();
    common::git_commit_all(project.dir.path(), "add person");

    let output = project.run(&["--range", "HEAD~1", "HEAD", "--json"]);

    assert_eq!(duplicate_type_paths(&output), ["src/person.ts"]);
}

/// A staged change that declares no type reads no unchanged file.
#[cfg(unix)]
#[test]
fn staged_change_without_a_type_reads_no_unchanged_file() {
    let project = project_staging(&[], &[("src/util.ts", ANSWER)]);

    let output = project.run(&["--staged", "--json"]);

    assert!(duplicate_type_paths(&output).is_empty());
    assert_eq!(project.calls("source"), ["src/util.ts"]);
}

/// A four-property interface whose names differ from `src/user.ts`'s.
const RENAMED: &str = "export interface Renamed { a: number; b: string; c: string; d: number }\n";
/// An interface identical to `src/user.ts`'s.
const PERSON: &str = "export interface Person { id: number; name: string; email: string; age: number }\n";

/// A changed file is reported in full.
/// An edit outside its types still reports its copy of an unchanged type.
#[cfg(unix)]
#[test]
fn staged_edit_outside_any_type_still_reports_the_file_s_duplicate() {
    let project = project_staging(
        &[
            ("src/renamed.ts", RENAMED),
            ("src/person.ts", &format!("{PERSON}export const v = 1;\n")),
        ],
        &[("src/person.ts", &format!("{PERSON}export const v = 2;\n"))],
    );

    let output = project.run(&["--staged", "--json"]);

    assert_eq!(duplicate_type_paths(&output), ["src/person.ts"]);
    assert_eq!(project.calls("source"), ["src/person.ts", "src/user.ts"]);
}

/// An interface turned into a copy by an edit in its body is reported.
/// The edit adds or renames a property.
#[cfg(unix)]
#[test]
fn staged_edit_inside_an_interface_body_is_compared() {
    for committed in [
        "export interface Person { id: number; name: string; email: string }\n",
        "export interface Person { id: number; name: string; mail: string; age: number }\n",
    ] {
        let project = project_staging(&[("src/person.ts", committed)], &[("src/person.ts", PERSON)]);

        let output = project.run(&["--staged", "--json"]);

        assert_eq!(duplicate_type_paths(&output), ["src/person.ts"], "{committed}");
    }
}

/// A new interface is compared by the names the checker resolves.
/// The fake resolves the trailing comment's names too.
/// A real checker resolves inherited names the same way.
#[cfg(unix)]
#[test]
fn staged_new_interface_is_compared() {
    for (reference, staged) in [
        (RENAMED, PERSON),
        (
            "export interface R { aa: number; bb: string; cc: string; dd: number }\n",
            "export interface N { cc: string; dd: number } // aa: number; bb: string\n",
        ),
    ] {
        let project = project_staging(
            &[("src/renamed.ts", reference), ("src/person.ts", "export const v = 1;\n")],
            &[("src/person.ts", &format!("export const v = 1;\n{staged}"))],
        );

        let output = project.run(&["--staged", "--json"]);

        assert_eq!(duplicate_type_paths(&output), ["src/person.ts"], "{staged}");
    }
}

/// An unchanged interface may resolve to more names than its own.
/// So one whose own names are a subset of the changed type's is read.
#[cfg(unix)]
#[test]
fn reference_interface_whose_resolved_names_exceed_its_own_is_kept() {
    let project = project_staging(
        &[(
            "src/renamed.ts",
            "export interface B { cc: string; dd: number } // aa: number; bb: string\n",
        )],
        &[(
            "src/person.ts",
            "export interface P { aa: number; bb: string; cc: string; dd: number }\n",
        )],
    );

    let output = project.run(&["--staged", "--json"]);

    assert_eq!(duplicate_type_paths(&output), ["src/person.ts"]);
    assert!(
        project.calls("source").contains(&"src/renamed.ts".to_owned()),
        "{:?}",
        project.calls("source")
    );
}

/// A staged four-property interface listed by the root config.
const CHANGED: &str =
    "export interface C { id: number; name: string; email: string; age: number }\n";
/// An interface whose names no changed type can resolve to.
const UNRELATED: &str = "export interface F { x: number; y: number }\n";

/// A git project holding `committed`, with `staged` then staged.
#[cfg(unix)]
fn project_staged(committed: &[(&str, &str)], staged: &[(&str, &str)]) -> FakeTypeAwareProject {
    let project = FakeTypeAwareProject::new(committed);
    let root = project.dir.path();
    std::fs::write(root.join(".gitignore"), "node_modules/\nchecker.log\n").unwrap();
    common::git_init(root);
    common::git_commit_all(root, "init");
    for (rel, content) in staged {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    common::git(root, &["add", "-A"]);
    project
}

/// An unchanged file none of whose types can match opens no program.
#[cfg(unix)]
#[test]
fn reference_with_unrelated_names_opens_no_program() {
    let project = project_staged(
        &[
            ("tsconfig.json", r#"{"files":["src/changed.ts"]}"#),
            ("src/changed.ts", "export const v = 1;\n"),
            ("other/tsconfig.json", r#"{"files":["g.ts"]}"#),
            ("other/g.ts", UNRELATED),
        ],
        &[("src/changed.ts", CHANGED)],
    );

    project.run(&["--staged", "--json"]);

    assert_eq!(project.calls("open"), ["tsconfig.json"]);
    assert_eq!(project.calls("source"), ["src/changed.ts"]);
}

/// A reference no config lists is found through a skipped reference.
/// The skipped reference's program imports it.
/// The second run adds `src/orphan.ts`, listed nowhere.
/// Its report pass then routes the unchecked files first.
#[cfg(unix)]
#[test]
fn unlisted_reference_is_found_through_a_filtered_out_reference_s_program() {
    let orphan: &[(&str, &str)] = &[("src/orphan.ts", "export interface O { p: string; q: string }\n")];
    for extra_staged in [&[][..], orphan] {
        let staged = [&[("src/changed.ts", CHANGED)][..], extra_staged].concat();
        let project = project_staged(
            &[
                ("tsconfig.json", r#"{"files":["src/changed.ts"]}"#),
                ("src/changed.ts", "export const v = 1;\n"),
                ("src/u.ts", "export interface U { id: number; name: string; email: string; age: number }\n"),
                ("sub/tsconfig.json", r#"{"files":["f.ts"],"imports":["../src/u.ts"]}"#),
                ("sub/f.ts", UNRELATED),
            ],
            &staged,
        );

        let output = project.run(&["--staged", "--json"]);

        assert_eq!(duplicate_type_paths(&output), ["src/changed.ts"], "{extra_staged:?}");
        assert!(
            project.calls("open").contains(&"sub/tsconfig.json".to_owned()),
            "{extra_staged:?}: {:?}",
            project.calls("open")
        );
    }
}

/// A git repository with every file staged.
/// Its `comply.toml` disables three rules under `src/gen/**`.
/// They are native TS, delegated oxlint and native Rust.
/// `src/gen` and `src/app` hold the same violations.
#[cfg(unix)]
fn overrides_fixture() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let write = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "comply.toml",
        "[overrides.\"src/gen/**\"]\ndisable = [\"boolean-naming\", \"no-debugger\", \"rust-no-unwrap\"]\n",
    );
    write(
        "Cargo.toml",
        "[package]\nname = \"overridden\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let rust = "pub fn first(v: Option<u8>) -> u8 {\n    v.unwrap()\n}\n";
    write("src/lib.rs", &format!("mod gen;\n{rust}"));
    write("src/gen/mod.rs", rust);
    let ts = "export function pick(a: boolean, b: boolean): number {\n  debugger;\n  return a ? (b ? 1 : 2) : 3;\n}\n";
    write("src/gen/a.ts", ts);
    write("src/app/b.ts", ts);
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "t@example.com"],
        &["config", "user.name", "t"],
        &["commit", "-q", "--allow-empty", "-m", "init"],
        &["add", "-A"],
    ] {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .status()
            .expect("git must be on PATH");
        assert!(status.success(), "git {args:?}");
    }
    dir
}

/// Runs comply with `args` from `cwd`, returning `(rule, path)` pairs.
/// The fake oxlint flags `no-debugger` in every `.ts` file.
/// It reports canonical paths, like the real one.
#[cfg(unix)]
fn overrides_scan(cwd: &std::path::Path, args: &[&std::ffi::OsStr]) -> Vec<(String, String)> {
    let (oxlint_bin, _oxlint_log, _) = path_shim(
        "oxlint",
        "[ \"$1\" = --version ] && { echo 'Version: 1.98.0'; exit 0; }\n\
         sep=''; printf '{\"diagnostics\":['\n\
         for f in \"$@\"; do case \"$f\" in *.ts)\n\
           abs=\"$(cd \"$(dirname \"$f\")\" && pwd -P)/$(basename \"$f\")\"\n\
           printf '%s{\"message\":\"debugger\",\"code\":\"eslint(no-debugger)\",\"filename\":\"%s\",\
         \"labels\":[{\"span\":{\"line\":2,\"column\":3}}]}' \"$sep\" \"$abs\"; sep=',';;\n\
         esac; done\n\
         echo ']}'\n",
    );
    let (_cargo_bin, _cargo_log, path) = path_shim(
        "cargo",
        "case \" $* \" in *' --version '*) echo 'cargo 1.90.0'; exit 0;; esac\n",
    );
    let output = common::comply()
        .env("PATH", format!("{}:{path}", oxlint_bin.path().display()))
        .current_dir(cwd)
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    let diagnostics: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)));
    diagnostics
        .iter()
        .map(|d| {
            let field = |key: &str| d[key].as_str().unwrap().to_owned();
            (field("ruleId"), field("path"))
        })
        .collect()
}

/// Asserts `rules` fire outside `src/gen` and are silenced inside it.
/// Ids compare exactly.
/// The ESM oxlint group reports a raw `eslint(no-debugger)`.
/// No comply id can disable that raw code.
#[cfg(unix)]
fn assert_overrides_honoured(found: &[(String, String)], rules: &[&str]) {
    for rule in rules {
        let in_dir = |dir: &str| found.iter().any(|(r, p)| r == rule && p.contains(dir));
        assert!(!in_dir("gen/"), "{rule} leaked into src/gen: {found:?}");
        assert!(
            in_dir("app/") || in_dir("lib.rs"),
            "{rule} no longer fires outside src/gen: {found:?}"
        );
    }
}

const OVERRIDDEN_RULES: [&str; 3] = ["boolean-naming", "no-debugger", "rust-no-unwrap"];

#[cfg(unix)]
#[test]
fn overrides_apply_to_an_absolute_path_scan_from_another_cwd() {
    let project = overrides_fixture();
    let elsewhere = TempDir::new().unwrap();
    let found = overrides_scan(elsewhere.path(), &[project.path().as_os_str()]);
    assert_overrides_honoured(&found, &OVERRIDDEN_RULES);
}

#[cfg(unix)]
#[test]
fn overrides_apply_to_an_absolute_path_scan_from_the_root() {
    let project = overrides_fixture();
    let found = overrides_scan(project.path(), &[project.path().as_os_str()]);
    assert_overrides_honoured(&found, &OVERRIDDEN_RULES);
}

#[cfg(unix)]
#[test]
fn overrides_apply_to_a_relative_scan_from_a_subdirectory() {
    let project = overrides_fixture();
    let found = overrides_scan(&project.path().join("src"), &[".".as_ref()]);
    assert_overrides_honoured(&found, &OVERRIDDEN_RULES);
}

#[cfg(unix)]
#[test]
fn overrides_apply_to_staged_from_a_subdirectory() {
    let project = overrides_fixture();
    let found = overrides_scan(&project.path().join("src"), &["--staged".as_ref()]);
    assert_overrides_honoured(&found, &OVERRIDDEN_RULES);
}
