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

/// A `.cjs` or `.cts` file takes its kin's rules.
/// It is never skipped as "no files to lint".
#[test]
fn commonjs_files_are_linted_like_their_module_kin() {
    for name in ["bad.cjs", "bad.cts"] {
        let (_dir, path) = write_ts_file(
            name,
            "function handleClick() { throw new Error('boom'); }\n",
        );
        common::comply()
            .arg(&path)
            .assert()
            .code(1)
            .stdout(predicate::str::contains(name));
    }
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

// Type-aware rules need a program from a tsconfig.json.
// Without one, they did not run: no "all clear".
// The fixture keeps them on; `write_ts_file` turns them off.
#[test]
fn no_tsconfig_is_refused_not_silently_skipped() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let path = dir.path().join("no_tsconfig.ts");
    std::fs::write(
        &path,
        "// comply-ignore: dead-export — isolated test file\n\
         export const GREETING = \"hello\";\n",
    )
    .unwrap();
    std::fs::write(
        path.with_file_name("no_tsconfig.test.ts"),
        "test('ok', () => {});\n",
    )
    .unwrap();
    common::comply()
        .arg(&path)
        .assert()
        .code(2)
        .stdout(predicate::str::contains("all clear").not())
        .stderr(
            predicate::str::contains("no tsconfig.json above them")
                .and(predicate::str::contains("no_tsconfig.ts"))
                .and(predicate::str::contains("Turn those rules off"))
                .and(predicate::str::contains("comply.toml, add a tsconfig.json"))
                .and(predicate::str::contains(".complyignore")),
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
