//! E2E regression tests — one per round of fixes, locking in the fix.

#[cfg(unix)]
#[path = "common/cargo_home.rs"]
mod cargo_home;
mod common;
#[path = "common/hermetic_git.rs"]
mod hermetic_git;

use common::write_ts_file;
use predicates::prelude::*;
use std::fs;
use tempfile::TempDir;

#[test]
fn marker_inside_string_literal_is_not_honored() {
    // Round 3: hardened marker matching to require leading whitespace only.
    // String literals containing "// comply-ignore: ..." must NOT register
    // a phantom suppression that swallows the next line.
    let source = "const fake = \"// comply-ignore: no-nested-ternary — bypass\";\nexport const x = a ? b ? 1 : 2 : 3;\n";
    let (_dir, path) = write_ts_file("phantom.ts", source);
    common::comply()
        .arg(&path)
        .assert()
        .stdout(predicate::str::contains("no-nested-ternary"));
}

#[test]
fn parse_errors_do_not_emit_phantom_diagnostics() {
    // Round 2: walker skips ERROR/MISSING subtrees so a truncated function
    // body doesn't emit a max-function-lines diagnostic on recovered junk.
    let source = "function f() { const x =\n";
    let (_dir, path) = write_ts_file("broken.ts", source);
    common::comply()
        .arg(&path)
        .assert()
        .stdout(predicate::str::contains("max-function-lines").not());
}

#[test]
fn jsx_files_use_tsx_grammar() {
    // Round 2: split Language::Tsx so .jsx/.tsx use LANGUAGE_TSX. Without
    // this, JSX expressions parse as ERROR nodes — either missing real
    // violations or emitting phantoms.
    let source =
        "export const App = () => <div onClick={() => { const x = a ? b ? 1 : 2 : 3; }}>x</div>;\n";
    let (_dir, path) = write_ts_file("app.jsx", source);
    common::comply()
        .arg(&path)
        .assert()
        .stdout(predicate::str::contains("no-nested-ternary"));
}

#[test]
fn banned_identifiers_does_not_flag_document_or_database() {
    // Round 1: added word-boundary check so "document"/"database"/"domain"
    // are not flagged for starting with "do".
    let source = "const document = {}; const database = {}; const domain = '';\n";
    let (_dir, path) = write_ts_file("words.ts", source);
    common::comply()
        .arg(&path)
        .assert()
        .stdout(predicate::str::contains("no-generic-names").not());
}

#[test]
fn trailing_comply_ignore_suppresses_current_line() {
    // Round 5: same-line trailing markers suppress the current line.
    let source =
        "export const x = a ? b ? 1 : 2 : 3; // comply-ignore: no-nested-ternary — boundary\n";
    let (_dir, path) = write_ts_file("trailing.ts", source);
    common::comply()
        .arg(&path)
        .assert()
        .stdout(predicate::str::contains("no-nested-ternary").not());
}

#[test]
fn bom_prefixed_file_honors_line_one_ignore() {
    // Round 4: strip leading UTF-8 BOM before scanning ignore markers,
    // otherwise line-1 ignores silently never apply.
    let source = "\u{FEFF}// comply-ignore: no-nested-ternary — startup boundary\nexport const x = a ? b ? 1 : 2 : 3;\n";
    let (_dir, path) = write_ts_file("bom.ts", source);
    common::comply()
        .arg(&path)
        .assert()
        .stdout(predicate::str::contains("no-nested-ternary").not());
}

#[test]
fn comply_ignore_above_jsdoc_suppresses_function_below() {
    // Regression for rbaumier/comply#185 — a per-function comply-ignore
    // marker sitting above a JSDoc block must still suppress the rule on
    // the function declaration below the doc comment. The suppression walk
    // must skip JSDoc lines to land on the actual declaration.
    let source = "// comply-ignore: cyclomatic-complexity — exhaustive dispatch over a union.\n\
        /**\n * Authorize a caller against an intent.\n */\n\
        export function authorize(intent: { kind: string }) {\n\
            if (intent.kind === 'a') return 1;\n\
            if (intent.kind === 'b') return 2;\n\
            if (intent.kind === 'c') return 3;\n\
            if (intent.kind === 'd') return 4;\n\
            if (intent.kind === 'e') return 5;\n\
            if (intent.kind === 'f') return 6;\n\
            if (intent.kind === 'g') return 7;\n\
            if (intent.kind === 'h') return 8;\n\
            if (intent.kind === 'i') return 9;\n\
            if (intent.kind === 'j') return 10;\n\
            if (intent.kind === 'k') return 11;\n\
            return 12;\n\
        }\n";
    let (_dir, path) = write_ts_file("authorize.ts", source);
    common::comply()
        .arg(&path)
        .assert()
        .stdout(predicate::str::contains("cyclomatic-complexity").not());
}

#[test]
fn comply_ignore_file_suppresses_unused_file_on_plugin_resolved_entry() {
    // A `.tsx` file unreachable from any static entry point (e.g. a TanStack
    // Start client entry whose
    // import is emitted by the Vite plugin's boot module, not user
    // source) must be excluded from `unused-file` when it starts with
    // `// comply-ignore-file: unused-file — <reason>`. The file-level
    // directive runs in the post-pass over diagnostics keyed by path,
    // so cross-file rules honour it the same way per-file rules do.
    let dir = TempDir::new().expect("failed to create temp dir");
    fs::create_dir_all(dir.path().join("src/app")).unwrap();
    fs::write(dir.path().join("index.ts"), "export const ENTRY = 1;\n").unwrap();
    fs::write(
        dir.path().join("src/app/client.tsx"),
        "// comply-ignore-file: unused-file — Vite plugin emits the import\n\
         import { hydrateRoot } from \"react-dom/client\";\n\
         export const HYDRATE = hydrateRoot;\n",
    )
    .unwrap();

    common::comply()
        .arg(dir.path())
        .assert()
        .stdout(predicate::str::contains("unused-file").not());
}

#[test]
fn migration_lock_timeout_ignores_framework_package_dirs() {
    // node-pg-migrate / db-migrate own source: the package directory name
    // contains `migrate` as a substring but is not a migrations directory.
    // The framework's own DDL builders must not be flagged for a missing
    // `SET lock_timeout`; a real file under `migrations/` still is.
    let dir = TempDir::new().expect("failed to create temp dir");
    common::without_type_aware_rules(dir.path());
    fs::create_dir_all(dir.path().join("node-pg-migrate/src/operations/tables")).unwrap();
    fs::write(
        dir.path()
            .join("node-pg-migrate/src/operations/tables/addConstraint.ts"),
        "export const add = (tableName: string) =>\n\
         `ALTER TABLE ${tableName} ADD CONSTRAINT fk FOREIGN KEY (id);`;\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("migrations")).unwrap();
    fs::write(
        dir.path().join("migrations/001_add_age.ts"),
        "export const up = `ALTER TABLE users ADD COLUMN age INT;`;\n",
    )
    .unwrap();

    common::comply()
        .arg(dir.path())
        .assert()
        // Framework package source must NOT get the lock-timeout warning…
        .stdout(
            predicate::str::is_match(
                r"addConstraint\.ts:\d+:\d+:.*\[migration-needs-lock-timeout\]",
            )
            .unwrap()
            .not(),
        )
        // …while the real migration file still does.
        .stdout(
            predicate::str::is_match(r"001_add_age\.ts:\d+:\d+:.*\[migration-needs-lock-timeout\]")
                .unwrap(),
        );
}

#[test]
fn sql_migration_rules_skip_test_dirs_and_host_code() {
    let dir = TempDir::new().expect("failed to create temp dir");
    common::without_type_aware_rules(dir.path());
    let both_defects = "ALTER TABLE t ADD CONSTRAINT t_a_chk CHECK (a > 0) NOT VALID;\n\
                        ALTER TABLE t VALIDATE CONSTRAINT t_a_chk;\n\
                        UPDATE t SET a = replace(a, 'x', 'y') WHERE id = 1;\n";
    let update = "UPDATE t SET a = replace(a, 'x', 'y') WHERE id = 1";
    for (path, content) in [
        ("migrations/002.sql", both_defects.to_string()),
        ("tests/migrations/002.sql", both_defects.to_string()),
        ("src/fix.sql", both_defects.to_string()),
        (
            "migrations/001_fix.rs",
            format!("fn up() {{ let q = \"{update}\"; }}\n"),
        ),
        (
            "migrations/001_fix.ts",
            format!("export const up = `{update}`;\n"),
        ),
    ] {
        let file = dir.path().join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }

    let output = common::comply().arg(dir.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let flagged: Vec<&str> = stdout
        .lines()
        .filter(|line| {
            line.contains("[sql-validate-constraint-separate-migration]")
                || line.contains("[sql-update-replace-needs-row-check]")
        })
        .collect();
    assert_eq!(flagged.len(), 2, "{stdout}");
    assert!(
        flagged
            .iter()
            .all(|line| line.contains("/migrations/002.sql") && !line.contains("/tests/")),
        "{stdout}"
    );
}

/// `line:column` of each `rule` finding of comply on `source`.
/// `source` is written at `file` in an empty project.
fn positions(rule: &str, file: &str, source: &str) -> Vec<String> {
    let dir = TempDir::new().expect("failed to create temp dir");
    common::without_type_aware_rules(dir.path());
    let path = dir.path().join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, source).unwrap();
    let output = common::comply().arg(dir.path()).output().unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains(&format!("[{rule}]")))
        .filter_map(|line| line.split(&format!("{file}:")).nth(1))
        .filter_map(|rest| rest.split(": ").next())
        .map(str::to_owned)
        .collect()
}

fn truncate_positions(file: &str, source: &str) -> Vec<String> {
    positions("sql-no-truncate-in-app", file, source)
}

#[test]
fn sql_comply_ignore_markers_are_sql_comments() {
    let migration = "-- comply-ignore-file: sql-create-index-concurrently — the table is empty at deploy\n\
                     CREATE INDEX idx_a ON t(a);\n\
                     -- comply-ignore: sql-no-truncate-in-app — resets the fixture table\n\
                     TRUNCATE TABLE fixtures;\n\
                     TRUNCATE TABLE sessions; -- comply-ignore: sql-no-truncate-in-app\n";
    let file = "migrations/005.sql";

    assert!(positions("sql-create-index-concurrently", file, migration).is_empty());
    assert!(truncate_positions(file, migration).is_empty());
    assert_eq!(
        positions("comply-ignore-missing-justification", file, migration),
        ["5:26"]
    );
}

#[test]
fn dockerfile_comply_ignore_marker_is_a_hash_comment() {
    let dockerfile = "FROM alpine:3.20\n\
                      # comply-ignore: dockerfile-absolute-workdir — the base image sets an absolute WORKDIR\n\
                      WORKDIR app\n\
                      WORKDIR src\n";

    let lines: Vec<String> = positions("dockerfile-absolute-workdir", "Dockerfile", dockerfile)
        .iter()
        .filter_map(|position| position.split(':').next())
        .map(str::to_owned)
        .collect();

    assert_eq!(lines, ["4"]);
}

#[test]
fn a_comply_ignore_marker_counts_only_in_a_comment_of_its_language() {
    // Each case comments the marker, then writes it as text.
    // In text, it changes nothing the rule reports.
    let compose = "services:\n  web:\n    image: nginx:1.25.3\n";
    let package = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";
    let ip = "const host = \"10.1.2.3\";\n";
    let vue = |script: String| {
        format!(
            "<script setup lang=\"ts\">\n{script}</script>\n<template><p>{{{{ host }}}}</p></template>\n"
        )
    };
    let cases = [
        (
            "ops/compose.yml",
            "compose-no-privileged",
            format!("{compose}    # @\n    privileged: true\n"),
            format!("{compose}    command: |\n      # @\n      run\n    privileged: true\n"),
        ),
        (
            "ops/compose.yml",
            "compose-no-privileged",
            format!("{compose}    # @\n    privileged: true\n"),
            format!("{compose}    labels:\n      a# @\n    privileged: true\n"),
        ),
        (
            "Cargo.toml",
            "cargo-release-profile-lto",
            format!("# @\n{package}"),
            format!("{package}description = \"\"\"\n# @\n\"\"\"\n"),
        ),
        (
            "src/lib.rs",
            "no-timing-attack",
            format!("// @\n{PLAIN_COMPARE}"),
            format!("pub const DOC: &str = r#\"\n// @\n\"#;\n{PLAIN_COMPARE}"),
        ),
        (
            "web/net.ts",
            "no-hardcoded-ip",
            format!("// @\n{ip}"),
            format!("const doc = `\n// @\n`;\n{ip}"),
        ),
        (
            "web/Net.vue",
            "no-hardcoded-ip",
            vue(format!("// @\n{ip}")),
            vue(format!("const doc = `\n// @\n`;\n{ip}")),
        ),
        (
            "app.css",
            "css-no-empty-block",
            "/* @ */\n.b {}\n".to_owned(),
            ".a { content: \"x\\\n/* @ */\"; }\n.b {}\n".to_owned(),
        ),
        (
            "Dockerfile",
            "dockerfile-apk-no-cache",
            "FROM alpine:3.20\n# @\nRUN apk add curl\n".to_owned(),
            "FROM alpine:3.20\nCOPY <<EOF /etc/motd\n# @\nEOF\nRUN apk add curl\n".to_owned(),
        ),
        (
            "Dockerfile",
            "dockerfile-apk-no-cache",
            "FROM alpine:3.20\n# @\nRUN apk add curl\n".to_owned(),
            "FROM alpine:3.20\nRUN <<EOF\n# @\ntrue\nEOF\nRUN apk add curl\n".to_owned(),
        ),
        (
            "nginx/site.conf",
            "nginx-add-header-always",
            "server {\n  # @\n  add_header X-Frame-Options DENY;\n}\n".to_owned(),
            "server {\n  add_header X-Note \"a\n# @\";\n  add_header X-Frame-Options DENY;\n}\n"
                .to_owned(),
        ),
    ];
    for (file, rule, comment, text) in cases {
        assert_only_a_comment_silences(rule, file, &comment, &text);
    }
}

/// A marker in `comment` silences `rule`.
/// One in `text` does not.
/// `@` stands for the marker.
fn assert_only_a_comment_silences(rule: &str, file: &str, comment: &str, text: &str) {
    let marker = format!("comply-ignore-file: {rule} — kept on purpose");
    let (comment, text) = (comment.replace('@', &marker), text.replace('@', &marker));
    assert_eq!(
        positions(rule, file, &comment),
        Vec::<String>::new(),
        "{file}:\n{comment}"
    );
    let reported = positions(rule, file, &text);
    assert!(!reported.is_empty(), "{file}:\n{text}");
    let plain = text.replace("comply-ignore", "comply-notice");
    assert_eq!(reported, positions(rule, file, &plain), "{file}:\n{text}");
}

#[test]
fn a_dockerfile_marker_after_an_instruction_is_text() {
    for instruction in [
        "ARG A=b # @",
        "ENV NOTE x # @",
        "ENV NOTE=x # @",
        "EXPOSE 80 # @",
        "FROM alpine:3.20 # @",
        "LABEL a=b \\\n  note=x # @",
        "LABEL note=x # @",
        "USER app # @",
        "WORKDIR /app # @",
    ] {
        assert_only_a_comment_silences(
            "dockerfile-apk-no-cache",
            "Dockerfile",
            "FROM alpine:3.20\nRUN echo a && \\\n  # @\n  echo b\nRUN apk add curl\n",
            &format!("FROM alpine:3.20\n{instruction}\nRUN apk add curl\n"),
        );
    }
}

#[test]
fn a_css_marker_in_a_bare_url_is_text() {
    for url in ["url(\n/* @ */\n)", "URL(data:image/svg+xml,/* @ */)"] {
        assert_only_a_comment_silences(
            "css-no-empty-block",
            "app.css",
            ".a { background: url(\"a.png\"); } /* @ */\n.b {}\n",
            &format!(".a {{ background: {url}; }}\n.b {{}}\n"),
        );
    }
}

#[test]
fn an_nginx_marker_in_a_word_or_a_lua_block_is_text() {
    let header = "server {\n  add_header X-Frame-Options DENY;\n}\n";
    let lua = "content_by_lua_block {\n  local s = [[ }\n  # @\n  ]] -- }\n}\n";
    for text in ["return 301 ${host}# @\n;", "rewrite ^/(a{2}# @\n) /x;", lua] {
        assert_only_a_comment_silences(
            "nginx-add-header-always",
            "nginx/site.conf",
            &format!("server {{ content_by_lua_block {{ a = {{}} }} }} # @\n{header}"),
            &format!("server {{ {text} }}\n{header}"),
        );
    }
}

#[test]
fn a_vue_marker_outside_a_comment_is_text() {
    let image = "<img src=\"x.png\">";
    for text in [
        "<p title=\"\n<!-- @ -->\n\">a</p>",
        "<p>{{ `\n<!-- @ -->\n` }}</p>",
        "<textarea>\n<!-- @ -->\n</textarea>",
        "<p>\n// @\n</p>",
    ] {
        assert_only_a_comment_silences(
            "a11y-alt-text",
            "web/Net.vue",
            &format!("<template>\n<p>a</p> <!-- @ -->\n{image}\n</template>\n"),
            &format!("<template>\n{text}\n{image}\n</template>\n"),
        );
    }
    for block in [
        "<style>\n.a { content: \"\\\n<!-- @ -->\"; }\n</style>",
        "<style>\n.a { content: \"\\\n// @\"; }\n</style>",
        "<docs>\n// @\n<!-- @ -->\n</docs>",
    ] {
        assert_only_a_comment_silences(
            "a11y-alt-text",
            "web/Net.vue",
            &format!("<template>{image}</template>\n<style>\n/* // @ */\n</style>\n"),
            &format!("<template>{image}</template>\n{block}\n"),
        );
    }
}

#[test]
fn a_sql_marker_in_copy_data_or_another_language_is_text() {
    let truncate = "TRUNCATE TABLE sessions;\n";
    for text in [
        "COPY notes (body) FROM stdin;\n-- @\n\\.\n",
        "CREATE FUNCTION f() RETURNS text LANGUAGE plperl AS $$\nmy $s = q{\n-- @\n};\n$$;\n",
        "CREATE FUNCTION f() RETURNS text AS $$\nmy $s = q{\n-- @\n};\n$$ LANGUAGE plperl;\n",
    ] {
        assert_only_a_comment_silences(
            "sql-no-truncate-in-app",
            "migrations/012.sql",
            &format!("COPY notes (body) FROM stdin;\nit's\n\\.\n-- @\n{truncate}"),
            &format!("{text}{truncate}"),
        );
    }
}

#[test]
fn a_javascript_marker_in_jsx_text_is_text() {
    let ip = "export const host = \"10.1.2.3\";\n";
    assert_only_a_comment_silences(
        "no-hardcoded-ip",
        "web/net.js",
        &format!("export const Note = () => <p>it's</p>;\n// @\n{ip}"),
        &format!("export const Note = () => <p>\n// @\n</p>;\n{ip}"),
    );
}

#[test]
fn an_eslint_config_counts_only_in_a_comment() {
    let (rule, file) = ("no-hardcoded-ip", "web/net.ts");
    let ip = "export const host = \"10.1.2.3\";\n";
    let config = format!("/* eslint {rule}: 0 */");
    let comment = format!("{config}\n{ip}");
    let text = format!("export const doc = `\n{config}\n`;\n{ip}");
    assert!(positions(rule, file, &comment).is_empty());
    assert_eq!(positions(rule, file, &text), ["4:22"]);
}

#[test]
fn sql_rules_read_statements_not_comments() {
    // A statement in a comment is no statement.
    // A commented word does not change the statement beside it.
    // The rules that ask for a comment still read it.
    let migration = "-- CREATE INDEX idx_old ON users(email);\n\
                     /* DROP TABLE legacy;\n\
                     \x20  ALTER TABLE users DROP COLUMN nickname; */\n\
                     -- Lookups by email from the sign-in form.\n\
                     CREATE INDEX idx_email ON users(email); -- CONCURRENTLY next time\n\
                     CREATE TABLE notes (\n\
                     \x20 id BIGINT PRIMARY KEY,\n\
                     \x20 /* archived_at TIMESTAMP, */\n\
                     \x20 title TEXT NOT NULL\n\
                     );\n";
    let rules = [
        "sql-create-index-concurrently",
        "sql-drop-table-no-cascade-warning",
        "sql-no-drop-column-without-expand",
        "sql-index-needs-rationale-comment",
        "sql-nullable-requires-comment",
    ];

    let found: Vec<(&str, Vec<String>)> = rules
        .into_iter()
        .map(|rule| (rule, positions(rule, "migrations/004.sql", migration)))
        .collect();

    let expected: Vec<(&str, Vec<String>)> = rules
        .into_iter()
        .map(|rule| match rule {
            "sql-create-index-concurrently" => (rule, vec!["5:1".to_owned()]),
            _ => (rule, Vec::new()),
        })
        .collect();
    assert_eq!(found, expected);
}

#[test]
fn sql_truncate_as_comment_trigger_event_or_privilege_is_not_reported() {
    let migration = "-- A row trigger never sees TRUNCATE.\n\
                     /* TRUNCATE would empty the trail. */\n\
                     CREATE OR REPLACE TRIGGER audit_log_guard_truncate\n\
                     \x20   BEFORE TRUNCATE ON audit.audit_log\n\
                     \x20   FOR EACH STATEMENT EXECUTE FUNCTION audit.guard();\n\
                     CREATE TRIGGER audit_log_guard_delete\n\
                     \x20   AFTER DELETE OR TRUNCATE ON audit.audit_log\n\
                     \x20   FOR EACH STATEMENT EXECUTE FUNCTION audit.guard();\n\
                     REVOKE TRUNCATE ON audit.audit_log FROM netir_writer;\n\
                     GRANT SELECT, TRUNCATE ON audit.audit_log TO netir_owner;\n";

    let positions = truncate_positions("migrations/003.sql", migration);
    assert!(positions.is_empty(), "{positions:#?}");
}

#[test]
fn sql_truncate_statement_is_reported_on_its_own_line() {
    let migration = "-- Reset.\n\
                     TRUNCATE TABLE a;\n\
                     TRUNCATE b, c CASCADE;\n\
                     TRUNCATE ONLY d;\n\
                     SELECT '--'; TRUNCATE f;\n\
                     CREATE FUNCTION wipe() RETURNS void LANGUAGE plpgsql AS $$\n\
                     BEGIN\n\
                     \x20   -- TRUNCATE in a comment is no statement.\n\
                     \x20   TRUNCATE e;\n\
                     END;\n\
                     $$;\n";

    assert_eq!(
        truncate_positions("migrations/003.sql", migration),
        ["2:1", "3:1", "4:1", "5:14", "9:5"]
    );
}

#[test]
fn sql_truncate_that_postgres_or_mysql_runs_is_reported() {
    // Each TRUNCATE runs on the engine named.
    // One engine's comment can be the other's code.
    // So it must stay visible.
    let cases = [
        // PostgreSQL: `\'` escapes the quote of an `E'…'` string.
        (
            "SELECT E'it\\'s -- x'; TRUNCATE TABLE users;\n",
            vec!["1:23"],
        ),
        // PostgreSQL: the closing `$$` ends what opened inside the string.
        ("SELECT $$ /* $$;\nTRUNCATE TABLE users;\n", vec!["2:1"]),
        ("SELECT $$--$$; TRUNCATE TABLE users;\n", vec!["1:16"]),
        (
            "COMMENT ON TABLE users IS $$User's table$$;\n\
             UPDATE settings SET pat = '/*';\n\
             TRUNCATE TABLE sessions;\n\
             TRUNCATE TABLE tokens;\n",
            vec!["3:1", "4:1"],
        ),
        // MySQL runs the content of `/*! … */`.
        ("/*!40000 TRUNCATE TABLE users */;\n", vec!["1:10"]),
        // MySQL: the first `*/` closes the comment.
        ("/* a /* b */ TRUNCATE TABLE users; -- */\n", vec!["1:14"]),
        // MySQL: a backslash escapes the quote of a `'…'` string.
        (
            "SELECT 'it\\'s -- x'; TRUNCATE TABLE users;\n",
            vec!["1:22"],
        ),
        // MySQL: `--` opens a comment only before a blank.
        ("SELECT 5--1; TRUNCATE TABLE users;\n", vec!["1:14"]),
        // An unclosed `/*` is an error to both: it hides nothing.
        ("SELECT 1; /* forgot\nTRUNCATE TABLE users;\n", vec!["2:1"]),
    ];
    for (migration, expected) in cases {
        assert_eq!(
            truncate_positions("migrations/003.sql", migration),
            expected,
            "{migration}"
        );
    }
}

#[test]
fn sql_truncate_in_a_mariadb_versioned_comment_is_reported() {
    // MariaDB runs the content of `/*M! … */`, as MySQL runs `/*! … */`.
    let migration = "/*M!100100 TRUNCATE TABLE audit_log */;\n";
    assert_eq!(
        truncate_positions("migrations/010.sql", migration),
        ["1:12"]
    );
}

#[test]
fn sql_truncate_that_postgres_runs_with_backslash_escapes_is_reported() {
    // With `standard_conforming_strings` off, PostgreSQL reads `\'` as a quote.
    // Its string then closes after `--`.
    // `#` is no comment to it.
    let migration = "SELECT 'a\\' -- ' # 1; TRUNCATE TABLE audit_log;\n";
    assert_eq!(
        truncate_positions("migrations/011.sql", migration),
        ["1:23"]
    );
}

#[test]
fn sql_truncate_in_a_hyphenated_name_is_no_statement() {
    // A rule id like `sql-no-truncate-in-app` holds the word.
    // It runs nothing.
    let named = "SELECT 'sql-no-truncate-in-app';\n";
    assert!(truncate_positions("migrations/012.sql", named).is_empty());
    // To PostgreSQL, `--x` is a comment.
    // The statement goes on.
    let commented = "TRUNCATE--x\nTABLE audit_log;\n";
    assert_eq!(truncate_positions("migrations/013.sql", commented), ["1:1"]);
}

#[test]
fn sql_truncate_followed_by_on_or_a_comma_or_a_parenthesis_is_no_statement() {
    // `ON`, `OR` or `,` follow a privilege or trigger event.
    // `(` follows MySQL's function.
    // A statement is followed by `TABLE`, `ONLY` or a name.
    // The word before it does not matter.
    let migration = "DELETE FROM dbo.after\n\
                     TRUNCATE TABLE users\n\
                     DELETE FROM t; -- or\n\
                     TRUNCATE TABLE sessions;\n\
                     CREATE PROCEDURE p() BEGIN DECLARE EXIT HANDLER FOR SQLEXCEPTION TRUNCATE TABLE t; END;\n\
                     GRANT TRUNCATE, SELECT ON t TO u;\n\
                     REVOKE GRANT OPTION FOR TRUNCATE ON t FROM u;\n\
                     CREATE TRIGGER g BEFORE TRUNCATE OR DELETE ON t FOR EACH STATEMENT EXECUTE FUNCTION g();\n\
                     SELECT TRUNCATE(price, 2) FROM items;\n";

    assert_eq!(
        truncate_positions("migrations/003.sql", migration),
        ["2:1", "4:1", "5:66"]
    );
}

#[test]
fn sql_comply_ignore_marker_in_a_dollar_string_is_text() {
    // To PostgreSQL, `$$ … $$` is a string.
    // The marker in it is text.
    let truncate = "SELECT $$ -- comply-ignore: sql-no-truncate-in-app — not a comment $$; \
                    TRUNCATE TABLE audit_log;\n";
    assert_eq!(truncate_positions("migrations/006.sql", truncate), ["1:72"]);

    let drop = "SELECT $$ -- comply-ignore: sql-no-drop-column-without-expand — z $$; \
                ALTER TABLE accounts DROP COLUMN legacy_flag;\n";
    assert_eq!(
        positions(
            "sql-no-drop-column-without-expand",
            "migrations/007.sql",
            drop
        ),
        ["1:1"]
    );
}

#[test]
fn sql_finding_after_a_comment_with_a_multibyte_character_keeps_its_column() {
    // The mask blanks `é` to two spaces.
    // The column is counted in the file.
    let migration = "/* purge é */ TRUNCATE TABLE sessions;\n";
    assert_eq!(
        truncate_positions("migrations/014.sql", migration),
        ["1:15"]
    );
}

#[test]
fn sql_comply_ignore_marker_in_a_string_over_lines_is_text() {
    // The string opened on line 1 closes on line 3.
    // The rule reports a line, at column 1.
    let migration = "INSERT INTO notes(body) VALUES ('a\n\
                     -- comply-ignore: sql-create-index-concurrently — z\n\
                     '); CREATE INDEX idx_email ON users(email);\n";
    assert_eq!(
        positions(
            "sql-create-index-concurrently",
            "migrations/008.sql",
            migration
        ),
        ["3:1"]
    );
}

#[test]
fn sql_truncate_after_a_marker_in_a_string_is_reported_where_it_runs() {
    // The rule id in the string names `truncate`.
    // It runs nothing.
    let migration = "INSERT INTO notes(body) VALUES ('a\n\
                     -- comply-ignore: sql-no-truncate-in-app — z\n\
                     '); TRUNCATE TABLE audit_log;\n";
    assert_eq!(truncate_positions("migrations/009.sql", migration), ["3:5"]);
}

#[test]
fn sql_comply_ignore_marker_counts_in_a_routine_body_and_a_block_comment() {
    // A `DO` block or a function body runs as plpgsql.
    // There, `--` opens a comment.
    // A lone block comment aims at the next line.
    let honored = [
        "DO $$ BEGIN\n  -- comply-ignore: sql-no-truncate-in-app — rebuilt\n  TRUNCATE users;\nEND $$;\n",
        "CREATE FUNCTION wipe() RETURNS void LANGUAGE plpgsql AS $$\nBEGIN\n  \
         -- comply-ignore: sql-no-truncate-in-app — rebuilt\n  TRUNCATE users;\nEND;\n$$;\n",
        "/* -- comply-ignore: sql-no-truncate-in-app — rebuilt */\nTRUNCATE TABLE users;\n",
    ];
    for migration in honored {
        assert!(
            truncate_positions("migrations/010.sql", migration).is_empty(),
            "{migration}"
        );
    }
    // `//` opens no SQL comment, so its marker is text.
    let slashes = "// comply-ignore: sql-no-truncate-in-app — rebuilt\nTRUNCATE TABLE users;\n";
    assert_eq!(truncate_positions("migrations/011.sql", slashes), ["2:1"]);
}

#[test]
fn sql_boolean_column_prefix_is_reported_on_the_line_declaring_the_column() {
    // The `;` in the comment ends no statement.
    // comply-ignore: sql-boolean-column-prefix — the defect under test.
    let migration = "-- Holds wait for diarization; see the worker.\n\
                     CREATE TABLE holds (\n\
                     \x20 id BIGINT PRIMARY KEY,\n\
                     \x20 active BOOLEAN NOT NULL\n\
                     );\n";
    assert_eq!(
        positions("sql-boolean-column-prefix", "migrations/012.sql", migration),
        ["4:1"]
    );
}

/// The three rules that read SQL in Rust string literals.
const SQL_RUST_RULES: [&str; 3] = [
    "sql-no-drop-column-without-expand",
    "sql-index-needs-rationale-comment",
    "sql-no-truncate-in-app",
];

/// Sorted `file:line:column` of each `rule` finding in `files`.
fn located(files: &[(&str, &str)], rule: &str) -> Vec<String> {
    let mut found: Vec<String> = findings(files, rule)
        .iter()
        .filter_map(|line| line.split(": ").next())
        .map(str::to_owned)
        .collect();
    found.sort();
    found
}

#[test]
fn sql_rules_report_rust_code_that_ships_whatever_its_name() {
    // A migration or a module named after tests ships.
    // `cfg_attr(test, …)` applies an attribute: the item ships too.
    let migration = "migration/src/m20250101_000001_drop_test_mode.rs";
    let files = [
        (
            migration,
            "pub const UP: &str = \"ALTER TABLE accounts DROP COLUMN test_mode;\";\n\
             pub const IDX: &str = \"CREATE INDEX idx_accounts_email ON accounts(email);\";\n",
        ),
        (
            "src/ab_test/reset.rs",
            "pub fn reset() -> &'static str {\n    \"TRUNCATE TABLE experiments;\"\n}\n",
        ),
        (
            "src/db.rs",
            "#[cfg_attr(test, allow(dead_code))]\n\
             pub fn purge_sessions() -> &'static str {\n    \"TRUNCATE TABLE sessions;\"\n}\n",
        ),
    ];

    let found = SQL_RUST_RULES.map(|rule| located(&files, rule));
    assert_eq!(
        found,
        [
            vec![format!("{migration}:1:22")],
            vec![format!("{migration}:2:24")],
            vec!["src/ab_test/reset.rs:2:5".into(), "src/db.rs:3:5".into()],
        ]
    );
}

#[test]
fn sql_rules_report_a_rust_module_named_like_a_test_file() {
    // Cargo builds `src/speed_test.rs` as a module.
    // It is no test target.
    let files = [(
        "src/speed_test.rs",
        "pub const RESET: &str = \"TRUNCATE TABLE samples;\";\n\
         pub const UP: &str = \"ALTER TABLE samples DROP COLUMN legacy;\";\n\
         pub const IDX: &str = \"CREATE INDEX idx_samples_at ON samples(at);\";\n",
    )];
    let found = SQL_RUST_RULES.map(|rule| located(&files, rule));
    assert_eq!(
        found,
        [
            ["src/speed_test.rs:2:22"],
            ["src/speed_test.rs:3:24"],
            ["src/speed_test.rs:1:25"],
        ]
    );
}

/// The `sql-no-truncate-in-app` findings with `gate` on the item.
/// Then with `gate` on the `mod` declaration of its file.
fn truncate_findings_under(gate: &str) -> [Vec<String>; 2] {
    let body = "pub fn reset() -> &'static str {\n    \"TRUNCATE TABLE sessions;\"\n}\n";
    let gated_item = format!("{gate}\n{body}");
    let gated_module = format!("{gate}\nmod db;\n");
    [
        located(&[("src/db.rs", &gated_item)], "sql-no-truncate-in-app"),
        located(
            &[("src/lib.rs", &gated_module), ("src/db.rs", body)],
            "sql-no-truncate-in-app",
        ),
    ]
}

#[test]
fn sql_rules_exempt_rust_code_under_cfg_test() {
    let none: Vec<String> = Vec::new();
    assert_eq!(
        truncate_findings_under("#[cfg(test)]"),
        [none.clone(), none]
    );
}

#[test]
fn sql_rules_exempt_rust_code_under_cfg_all_test() {
    // `all` needs each option, so `test` too.
    let none: Vec<String> = Vec::new();
    assert_eq!(
        truncate_findings_under("#[cfg(all(test, unix))]"),
        [none.clone(), none]
    );
}

#[test]
fn sql_rules_report_rust_code_under_cfg_any_test() {
    // `any` builds the item with the feature alone, outside tests.
    assert_eq!(
        truncate_findings_under("#[cfg(any(test, feature = \"seed\"))]"),
        [["src/db.rs:3:5"], ["src/db.rs:2:5"]]
    );
}

#[test]
fn sql_rules_report_rust_code_under_cfg_not_test() {
    assert_eq!(
        truncate_findings_under("#[cfg(not(test))]"),
        [["src/db.rs:3:5"], ["src/db.rs:2:5"]]
    );
}

/// The sorted files with a `rule` finding among `files`.
fn files_reported(files: &[(&str, &str)], rule: &str) -> Vec<String> {
    let mut found: Vec<String> = located(files, rule)
        .iter()
        .filter_map(|place| place.split(':').next())
        .map(str::to_owned)
        .collect();
    found.dedup();
    found
}

const CONCAT_SQL: &str = "pub fn load(id: u64) -> String {\n    format!(\"SELECT name FROM users WHERE id = {}\", id)\n}\n";
const PLAIN_COMPARE: &str =
    "pub fn check(password: &str, input: &str) -> bool {\n    password == input\n}\n";

#[test]
fn rust_security_rules_report_shipped_code_named_after_tests() {
    // A module named after tests or docs ships.
    // `cfg_attr(test, …)` applies an attribute: the item ships too.
    // Only the `#[cfg(test)] mod speed_test;` gate keeps code out.
    let under_cfg_attr = |body: &str| format!("#[cfg_attr(test, allow(dead_code))]\n{body}");
    let db = under_cfg_attr(CONCAT_SQL);
    let auth = under_cfg_attr(PLAIN_COMPARE);
    let witness = format!("{CONCAT_SQL}{PLAIN_COMPARE}");
    let files = [
        (
            "src/lib.rs",
            "pub mod ab_test;\npub mod auth;\npub mod db;\npub mod docs;\n#[cfg(test)]\nmod speed_test;\n",
        ),
        ("src/ab_test/mod.rs", "pub mod query;\n"),
        ("src/ab_test/query.rs", CONCAT_SQL),
        ("src/db.rs", db.as_str()),
        ("src/auth.rs", auth.as_str()),
        ("src/docs/mod.rs", PLAIN_COMPARE),
        ("src/speed_test.rs", witness.as_str()),
    ];
    assert_eq!(
        files_reported(&files, "db-no-string-concat-sql"),
        ["src/ab_test/query.rs", "src/db.rs"]
    );
    assert_eq!(
        files_reported(&files, "no-timing-attack"),
        ["src/auth.rs", "src/docs/mod.rs"]
    );
}

#[test]
fn security_and_data_rules_judge_rust_and_sql_names_by_the_build() {
    // The other security rules skipped these paths by name alone.
    // The `#[cfg(test)] mod fixtures;` gate still keeps its module out.
    let weak_hash = "pub fn digest(data: &[u8]) -> [u8; 16] {\n    md5::compute(data).0\n}\n";
    let logging = "pub fn login(password: &str) {\n    log::info!(\"login {}\", password);\n}\n";
    let debug_secret = "#[derive(Debug)]\npub struct ApiKey {\n    pub value: String,\n}\n";
    let shipped = format!("{weak_hash}{logging}{debug_secret}");
    let secret = "pub const API_KEY: &str = \"abcd1234567890abcdef\";\n";
    let varchar = "CREATE TABLE speed_samples (name VARCHAR(20));\n";
    let fixtures = format!("{shipped}{secret}");
    let files = [
        (
            "src/lib.rs",
            "pub mod ab_test;\npub mod docs;\npub mod keys;\n#[cfg(test)]\nmod fixtures;\n",
        ),
        ("src/ab_test/mod.rs", "pub mod hash_test;\n"),
        ("src/ab_test/hash_test.rs", shipped.as_str()),
        ("src/docs/mod.rs", shipped.as_str()),
        ("src/keys/mod.rs", "pub mod demo;\n"),
        ("src/keys/demo/mod.rs", secret),
        ("src/fixtures/mod.rs", fixtures.as_str()),
        ("migrations/V7__speed_test.sql", varchar),
        ("db/tests/seed.sql", varchar),
    ];
    for rule in [
        "no-weak-hashing",
        "no-confidential-logging",
        "rust-secret-type-derives-debug",
    ] {
        assert_eq!(
            files_reported(&files, rule),
            ["src/ab_test/hash_test.rs", "src/docs/mod.rs"],
            "{rule}"
        );
    }
    assert_eq!(
        files_reported(&files, "no-hardcoded-secret"),
        ["src/keys/demo/mod.rs"]
    );
    assert_eq!(
        files_reported(&files, "sql-no-varchar"),
        ["migrations/V7__speed_test.sql"]
    );
}

#[test]
fn rust_runtime_rules_report_shipped_modules_named_after_tests_or_docs() {
    // These rules also skipped Rust paths by name alone.
    // The `#[cfg(test)] mod fixtures;` gate still keeps its module out.
    let body = "pub fn matcher(pattern: &str) { let _r = Regex::new(pattern); }\n\
                pub fn read(p: *const u8) -> u8 { unsafe { *p } }\n\
                pub fn url() -> String { std::env::var(\"URL\").unwrap() }\n\
                pub async fn fetch(url: &str) { let _r = reqwest::get(url).await; }\n\
                pub fn git() { std::process::Command::new(\"git\").output().ok(); }\n\
                pub fn queue() { let _q = tokio::sync::mpsc::unbounded_channel::<u8>(); }\n";
    let files = [
        (
            "src/lib.rs",
            "pub mod api_test;\npub mod docs;\npub mod examples;\n#[cfg(test)]\nmod fixtures;\n",
        ),
        ("src/api_test.rs", body),
        ("src/docs/mod.rs", body),
        ("src/examples/mod.rs", body),
        ("src/fixtures/mod.rs", body),
    ];
    let shipped = ["src/api_test.rs", "src/docs/mod.rs", "src/examples/mod.rs"];
    for rule in [
        "no-new-regex-with-variable",
        "rust-undocumented-unsafe",
        "rust-env-var-unwrap-at-runtime",
        "timeout-on-io",
        "timeout-on-external-command",
        "rust-unbounded-channel",
    ] {
        assert_eq!(files_reported(&files, rule), shipped, "{rule}");
    }
}

const APP_MANIFEST: &str =
    "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n";
const UNSAFE_READ: &str = "pub fn first(v: &[u8]) -> u8 {\n    unsafe { *v.get_unchecked(0) }\n}\n";

#[test]
fn a_fuzz_engine_the_release_build_leaves_out_keeps_the_crate_judged() {
    // A fuzz harness has `cargo-fuzz = true` or a required engine.
    // A dev or optional engine leaves `src/` shipping.
    let engine_manifest = "[package]\nname = \"libfuzzer-sys\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\npath = \"lib.rs\"\n";
    let command = "pub fn list() -> std::io::Result<std::process::Output> {\n    \
                   std::process::Command::new(\"ls\").output()\n}\n";
    let reported = |deps: &str, rule: &str| {
        let manifest = format!("{APP_MANIFEST}\n{deps}");
        files_reported(
            &[
                ("Cargo.toml", manifest.as_str()),
                ("vendor/libfuzzer-sys/Cargo.toml", engine_manifest),
                ("vendor/libfuzzer-sys/lib.rs", ""),
                ("src/lib.rs", "pub mod auth;\npub mod cmd;\npub mod raw;\n"),
                ("src/auth.rs", PLAIN_COMPARE),
                ("src/cmd.rs", command),
                ("src/raw.rs", UNSAFE_READ),
            ],
            rule,
        )
    };
    let dev = "[dev-dependencies]\nlibfuzzer-sys = { path = \"vendor/libfuzzer-sys\" }\n";
    let optional =
        "[dependencies]\nlibfuzzer-sys = { path = \"vendor/libfuzzer-sys\", optional = true }\n";
    for deps in [dev, optional] {
        assert_eq!(
            reported(deps, "no-timing-attack"),
            ["src/auth.rs"],
            "{deps}"
        );
        assert_eq!(
            reported(deps, "rust-undocumented-unsafe"),
            ["src/raw.rs"],
            "{deps}"
        );
        assert_eq!(
            reported(deps, "timeout-on-external-command"),
            ["src/cmd.rs"],
            "{deps}"
        );
    }
    let required = "[dependencies]\nlibfuzzer-sys = { path = \"vendor/libfuzzer-sys\" }\n";
    assert!(reported(required, "no-timing-attack").is_empty());
}

#[test]
fn a_binary_declared_under_examples_ships_with_its_modules() {
    // `[[bin]] path =` builds a release target in any directory.
    // `examples/demo.rs` stays an example, out of release.
    let manifest =
        format!("{APP_MANIFEST}\n[[bin]]\nname = \"server\"\npath = \"examples/server.rs\"\n");
    let defects = format!("{PLAIN_COMPARE}{UNSAFE_READ}pub static mut COUNTER: u32 = 0;\n");
    let server = format!("mod auth;\n{defects}fn main() {{}}\n");
    let demo = format!("{defects}fn main() {{}}\n");
    let files = [
        ("Cargo.toml", manifest.as_str()),
        ("src/lib.rs", ""),
        ("examples/server.rs", server.as_str()),
        ("examples/auth/mod.rs", defects.as_str()),
        ("examples/demo.rs", demo.as_str()),
    ];
    for rule in [
        "no-timing-attack",
        "rust-undocumented-unsafe",
        "rust-no-static-mut",
    ] {
        assert_eq!(
            files_reported(&files, rule),
            ["examples/auth/mod.rs", "examples/server.rs"],
            "{rule}"
        );
    }
}

#[test]
fn rust_rules_judge_a_docs_module_the_library_ships() {
    // A `src/` module named `docs` ships with the library.
    // Cargo builds `examples/` and `benches/` out of release.
    // A top `docs/` file belongs to no target.
    let unsafe_code = "pub struct Handle(pub *mut u8);\nunsafe impl Send for Handle {}\n\
                       pub static mut COUNTER: u32 = 0;\n";
    let target = format!("{unsafe_code}fn main() {{}}\n");
    let files = [
        ("Cargo.toml", APP_MANIFEST),
        ("src/lib.rs", "pub mod docs;\npub mod sync;\n"),
        ("src/docs/mod.rs", unsafe_code),
        ("src/sync.rs", unsafe_code),
        ("examples/demo.rs", target.as_str()),
        ("benches/load.rs", target.as_str()),
        ("docs/snippet.rs", unsafe_code),
    ];
    for rule in ["rust-unsafe-impl-without-comment", "rust-no-static-mut"] {
        assert_eq!(
            files_reported(&files, rule),
            ["src/docs/mod.rs", "src/sync.rs"],
            "{rule}"
        );
    }
}

const LIST_FILES: &str = "pub fn list() -> std::io::Result<std::process::Output> {\n    \
                          std::process::Command::new(\"ls\").output()\n}\n";
const SELECT_ALL: &str = "pub fn by_id(id: &str) -> String {\n    format!(\"SELECT * FROM users WHERE id = {}\", id)\n}\n";
const RESET_SESSIONS: &str = "pub const RESET: &str = \"TRUNCATE TABLE sessions;\";\n";

/// Rules that judge only the code a build ships.
const SHIP_RULES: [&str; 6] = [
    "db-no-string-concat-sql",
    "no-timing-attack",
    "rust-undocumented-unsafe",
    "sql-no-select-star",
    "sql-no-truncate-in-app",
    "timeout-on-external-command",
];

/// One defect for each rule of [`SHIP_RULES`].
fn shipped_defects() -> String {
    format!("{PLAIN_COMPARE}{UNSAFE_READ}{LIST_FILES}{SELECT_ALL}{RESET_SESSIONS}")
}

/// The `rules` reporting `file` in a project of `files`.
fn rules_reporting(files: &[(&str, &str)], file: &str, rules: &[&str]) -> Vec<String> {
    let lines = report(files);
    rules
        .iter()
        .filter(|rule| {
            lines.iter().any(|line| {
                line.starts_with(&format!("{file}:")) && line.contains(&format!("[{rule}]"))
            })
        })
        .map(|rule| (*rule).to_owned())
        .collect()
}

#[test]
fn a_module_one_release_root_declares_ships_whatever_gate_another_puts_on_it() {
    // A `#[path]` declaration names its file.
    // A `[lib] path` root declares modules too.
    // One ungated declaration ships the file.
    let helper = shipped_defects();
    let tool = "#[path = \"../helper.rs\"]\nmod helper;\n\
                fn main() {\n    println!(\"{}\", helper::check(\"a\", \"b\"));\n}\n";
    let core_manifest = format!("{APP_MANIFEST}\n[lib]\npath = \"src/core.rs\"\n");
    let gated = "#[cfg(test)]\nmod helper;\n";
    let renamed = "#[cfg(test)]\nmod helper;\n#[path = \"helper.rs\"]\npub mod runtime;\n";
    let projects = [
        vec![
            ("Cargo.toml", APP_MANIFEST),
            ("src/lib.rs", gated),
            ("src/bin/tool.rs", tool),
        ],
        vec![("Cargo.toml", APP_MANIFEST), ("src/lib.rs", renamed)],
        vec![
            ("Cargo.toml", core_manifest.as_str()),
            ("src/core.rs", "pub mod helper;\n"),
            ("src/main.rs", "#[cfg(test)]\nmod helper;\nfn main() {}\n"),
        ],
    ];
    for mut files in projects {
        files.push(("src/helper.rs", helper.as_str()));
        assert_eq!(
            rules_reporting(&files, "src/helper.rs", &SHIP_RULES),
            SHIP_RULES,
            "{files:?}"
        );
    }
}

#[test]
fn a_file_outside_src_a_release_root_declares_ships() {
    // `#[path]` can reach into `tests/` or `examples/`.
    // An inline `mod` block nests the files it declares.
    let helper = shipped_defects();
    let no_examples = APP_MANIFEST.replace("edition", "autoexamples = false\nedition");
    let server_manifest =
        format!("{APP_MANIFEST}\n[[bin]]\nname = \"server\"\npath = \"examples/server.rs\"\n");
    let server = "mod api {\n    pub mod auth;\n}\n\
                  fn main() {\n    let _ = api::auth::check(\"a\", \"b\");\n}\n";
    let projects = [
        (
            "tests/common/mod.rs",
            vec![
                ("Cargo.toml", APP_MANIFEST),
                (
                    "src/lib.rs",
                    "#[path = \"../tests/common/mod.rs\"]\npub mod common;\n",
                ),
            ],
        ),
        (
            "examples/common.rs",
            vec![
                ("Cargo.toml", no_examples.as_str()),
                (
                    "src/lib.rs",
                    "#[path = \"../examples/common.rs\"]\npub mod common;\n",
                ),
            ],
        ),
        (
            "examples/api/auth.rs",
            vec![
                ("Cargo.toml", server_manifest.as_str()),
                ("src/lib.rs", ""),
                ("examples/server.rs", server),
            ],
        ),
    ];
    for (shipped, mut files) in projects {
        files.push((shipped, helper.as_str()));
        assert_eq!(
            rules_reporting(&files, shipped, &SHIP_RULES),
            SHIP_RULES,
            "{shipped}"
        );
    }
}

#[test]
fn a_file_a_macro_or_a_conditional_path_loads_ships() {
    // Another root gates the same file on `test`.
    // The library's own declaration ships it.
    let helper = shipped_defects();
    let macro_rules = "macro_rules! modules { ($($item:tt)*) => { $($item)* } }\n";
    let invoked = format!("{macro_rules}modules! {{ pub mod helper; }}\n");
    // The shape of the `cfg-if` crate, without the dependency.
    let cfg_if = "macro_rules! cfg_if {\n    \
                  (if #[cfg($meta:meta)] { $($item:item)* }) => { $(#[cfg($meta)] $item)* };\n}\n\
                  cfg_if! {\n    if #[cfg(unix)] {\n        pub mod helper;\n    }\n}\n";
    let reloaded = "#[path = \"a.rs\"]\npub mod renamed;\npub mod a;\n";
    let twin = "mod helper;";
    let projects = [
        (
            "src/helper.rs",
            twin,
            "#[cfg_attr(not(test), path = \"helper.rs\")]\npub mod db;\n",
        ),
        ("src/helper.rs", twin, cfg_if),
        ("src/helper.rs", twin, invoked.as_str()),
        ("src/helper.rs", twin, "include!(\"helper.rs\");\n"),
        (
            "src/api/helper.rs",
            "#[path = \"api/helper.rs\"]\nmod twin;",
            "#[path = \"api\"]\npub mod inner {\n    pub mod helper;\n}\n",
        ),
        ("src/a/b.rs", "#[path = \"a/b.rs\"]\nmod twin;", reloaded),
    ];
    for (shipped, twin, library) in projects {
        let main = format!("#[cfg(test)]\n{twin}\nfn main() {{}}\n");
        let files = [
            ("Cargo.toml", APP_MANIFEST),
            ("src/lib.rs", library),
            ("src/main.rs", main.as_str()),
            ("src/db.rs", ""),
            ("src/a.rs", "pub mod b;\n"),
            ("src/b.rs", ""),
            (shipped, helper.as_str()),
        ];
        assert_eq!(
            rules_reporting(&files, shipped, &SHIP_RULES),
            SHIP_RULES,
            "{library}"
        );
    }
}

#[test]
fn a_file_only_a_test_build_loads_does_not_ship() {
    // `#[path]` keeps the gate of its item.
    // So does an inline `mod`.
    // `[[test]] path` builds a test target in any directory.
    let helper = shipped_defects();
    let test_target = format!("{APP_MANIFEST}\n[[test]]\nname = \"api\"\npath = \"it/api.rs\"\n");
    let renamed = "#[cfg(test)]\n#[path = \"parse_tests.rs\"]\nmod tests;\n";
    let renamed_first = "#[path = \"parse_tests.rs\"]\n#[cfg(test)]\nmod tests;\n";
    let projects = [
        ("src/parse_tests.rs", APP_MANIFEST, renamed),
        ("src/parse_tests.rs", APP_MANIFEST, renamed_first),
        (
            "src/parse/unit.rs",
            APP_MANIFEST,
            "#[cfg(test)]\n#[path = \"parse/unit.rs\"]\nmod tests;\n",
        ),
        (
            "src/parse/checks/helper.rs",
            APP_MANIFEST,
            "#[cfg(test)]\nmod checks {\n    mod helper;\n}\n",
        ),
        ("it/api.rs", test_target.as_str(), ""),
    ];
    for (file, manifest, parse) in projects {
        let files = [
            ("Cargo.toml", manifest),
            ("src/lib.rs", "pub mod parse;\n"),
            ("src/parse.rs", parse),
            (file, helper.as_str()),
        ];
        let none: [&str; 0] = [];
        assert_eq!(
            rules_reporting(&files, file, &SHIP_RULES),
            none,
            "{file}: {parse}"
        );
    }
}

#[test]
fn a_module_named_like_a_test_file_ships_unless_a_test_gate_declares_it() {
    // `src/test_*.rs` is a module, not a test target.
    // Only its `mod` declaration decides.
    let queue = "pub fn queue() -> usize {\n    let (tx, rx) = std::sync::mpsc::channel();\n    \
                 for i in 0..3u8 {\n        let _ = tx.send(i);\n    }\n    \
                 drop(tx);\n    rx.try_iter().count()\n}\n";
    let body = format!("{}{queue}", shipped_defects());
    let main = "mod test_dir_leftover;\n#[cfg(test)]\nmod test_gated;\n\
                fn main() {\n    let _ = test_dir_leftover::queue();\n}\n";
    let files = [
        ("Cargo.toml", APP_MANIFEST),
        ("src/main.rs", main),
        ("src/test_dir_leftover.rs", body.as_str()),
        ("src/test_gated.rs", body.as_str()),
    ];
    let mut rules = SHIP_RULES.to_vec();
    rules.push("rust-unbounded-channel");
    assert_eq!(
        rules_reporting(&files, "src/test_dir_leftover.rs", &rules),
        rules
    );
    assert!(rules_reporting(&files, "src/test_gated.rs", &rules).is_empty());
}

#[test]
fn rust_unbounded_channel_reports_each_unbounded_constructor_and_no_bounded_one() {
    // An `as` rename names the same constructor.
    let body = |statement: &str| {
        format!(
            "pub fn run() {{\n    {statement}\n    for i in 0..3 {{\n        \
             let _ = tx.send(i);\n    }}\n    drop(rx);\n}}\n"
        )
    };
    let unbounded = [
        "let (tx, rx) = std::sync::mpsc::channel::<u8>();",
        "let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<u8>();",
        "let (tx, rx): (tokio::sync::mpsc::UnboundedSender<u8>, _) = \
         tokio::sync::mpsc::unbounded_channel();",
        "let (tx, rx) = crossbeam::channel::unbounded::<u8>();",
        "let (tx, rx): (crossbeam::channel::Sender<u8>, _) = crossbeam::channel::unbounded();",
        "let (tx, rx): (crossbeam_channel::Sender<u8>, _) = crossbeam_channel::unbounded();",
        "use tokio::sync::mpsc::unbounded_channel as uc;\n    let (tx, rx) = uc::<u8>();",
        "use crossbeam_channel::unbounded as ub;\n    let (tx, rx) = ub::<u8>();",
        "use std::sync::mpsc::channel as chan;\n    let (tx, rx) = chan::<u8>();",
        "use tokio::sync::mpsc as queue;\n    let (tx, rx) = queue::unbounded_channel::<u8>();",
    ];
    let bounded = [
        "let (tx, rx) = std::sync::mpsc::sync_channel::<u8>(4);",
        "let (tx, rx) = tokio::sync::mpsc::channel::<u8>(4);",
        "let (tx, rx) = crossbeam::channel::bounded::<u8>(4);",
        "use tokio::sync::mpsc::channel as uc;\n    let (tx, rx) = uc::<u8>(4);",
    ];
    let reported = |statement: &&str| {
        !positions("rust-unbounded-channel", "src/queue.rs", &body(statement)).is_empty()
    };
    let missed: Vec<_> = unbounded.iter().filter(|s| !reported(s)).collect();
    let flagged: Vec<_> = bounded.iter().filter(|s| reported(s)).collect();
    assert_eq!((missed, flagged), (vec![], vec![]));
}

// A rename binds its own scope only.
#[test]
fn rust_unbounded_channel_follows_no_rename_of_another_scope() {
    const IMPORT: &str = "use std::sync::mpsc;\n";
    const CALL: &str = "pub fn run() {\n    let (tx, rx) = mpsc::channel();\n    \
        for i in 0..3 {\n        let _ = tx.send(i);\n    }\n    drop(rx);\n}\n";
    let call_of = |name: &str| CALL.replace("mpsc::channel", name);
    let unbounded = [
        // Another module, a child module, then another function.
        format!("mod a {{\n    use crate::fake as mpsc;\n}}\n{IMPORT}{CALL}"),
        format!("{IMPORT}{CALL}mod a {{\n    use crate::fake as mpsc;\n}}\n"),
        format!("use crate::fake as mpsc;\nmod a {{\n{IMPORT}{CALL}}}\n"),
        format!("{IMPORT}fn other() {{\n    use crate::fake as mpsc;\n}}\n{CALL}"),
        // The nearer import wins.
        format!(
            "use crate::fake as mpsc;\n{}",
            CALL.replace("let (tx", "use std::sync::mpsc;\n    let (tx")
        ),
        // One build sees the rename, the other does not.
        format!("#[cfg(test)]\nuse crate::fake as mpsc;\n#[cfg(not(test))]\n{IMPORT}{CALL}"),
        format!(
            "#[cfg(test)]\nuse crate::fake as q;\n#[cfg(not(test))]\n\
             use std::sync::mpsc as q;\n{}",
            call_of("q::channel")
        ),
        format!(
            "mod a {{\n    use crate::fake as unbounded;\n}}\n\
             use flume::unbounded;\n{}",
            call_of("unbounded")
        ),
        // A rename seen from a block and a nested function.
        format!("use std::sync::mpsc as q;\n{}", call_of("q::channel")),
        CALL.replace(
            "let (tx, rx) = mpsc::channel();",
            "use std::sync::mpsc as q;\n    fn make() -> u8 {\n        \
             let (tx, rx) = q::channel();\n        for i in 0..3 {\n            \
             let _ = tx.send(i);\n        }\n        drop(rx);\n        0\n    }\n    \
             let (tx, rx) = (make(), 0);",
        ),
    ];
    let bounded = [
        format!("use crate::fake as mpsc;\n{CALL}"),
        format!(
            "{IMPORT}{}",
            CALL.replace("let (tx", "use crate::fake as mpsc;\n    let (tx")
        ),
    ];
    let reported =
        |source: &&String| !positions("rust-unbounded-channel", "src/queue.rs", source).is_empty();
    let missed: Vec<_> = unbounded.iter().filter(|s| !reported(s)).collect();
    let flagged: Vec<_> = bounded.iter().filter(|s| reported(s)).collect();
    assert_eq!((missed, flagged), (vec![], vec![]));
}

/// What comply reports for `rule` in a project of `files`.
/// Each line leaves out the project root.
fn findings(files: &[(&str, &str)], rule: &str) -> Vec<String> {
    report(files)
        .into_iter()
        .filter(|line| line.contains(&format!("[{rule}]")))
        .collect()
}

/// What comply reports in a project of `files`.
/// Each line leaves out the project root.
fn report(files: &[(&str, &str)]) -> Vec<String> {
    let dir = TempDir::new().expect("failed to create temp dir");
    common::without_type_aware_rules(dir.path());
    for (name, content) in files {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    let output = common::comply().arg(dir.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let roots = [
        fs::canonicalize(dir.path()).unwrap().display().to_string(),
        dir.path().display().to_string(),
    ];
    stdout
        .lines()
        .filter_map(|line| {
            roots
                .iter()
                .find_map(|root| line.strip_prefix(root.as_str()))
        })
        .map(|rest| rest.trim_start_matches('/').to_owned())
        .collect()
}

/// The files reported `unused-file` in a project of `files`.
/// They are relative to its root, and sorted.
fn unused_files(files: &[(&str, &str)]) -> Vec<String> {
    let mut found: Vec<String> = findings(files, "unused-file")
        .iter()
        .filter_map(|line| line.split(':').next())
        .map(str::to_owned)
        .collect();
    found.sort();
    found
}

/// `<file> <export>` for each `dead-export` finding, sorted.
/// The project is made of `files`.
fn dead_exports(files: &[(&str, &str)]) -> Vec<String> {
    let mut found: Vec<String> = findings(files, "dead-export")
        .iter()
        .filter_map(|line| {
            Some(format!(
                "{} {}",
                line.split(':').next()?,
                line.split('`').nth(1)?
            ))
        })
        .collect();
    found.sort();
    found
}

/// The manifest of a React Router 7 app in framework mode.
const REACT_ROUTER_PACKAGE: &str = r#"{"name":"web","private":true,"type":"module","dependencies":{"react-router":"^7.9.3"},"devDependencies":{"@react-router/dev":"^7.9.5"}}"#;

#[test]
fn react_router_conventions_and_routes_ts_modules_are_entry_points() {
    let found = unused_files(&[
        (
            "front/package.json",
            r#"{"name":"front","private":true,"type":"module","dependencies":{"react-router":"^7.9.3"},"devDependencies":{"@react-router/dev":"^7.9.5"}}"#,
        ),
        (
            "front/react-router.config.ts",
            "export default { ssr: false };\n",
        ),
        (
            "front/app/root.tsx",
            "import { Shell } from \"./components/shell\";\nexport default function App() { return Shell; }\n",
        ),
        (
            "front/app/components/shell.tsx",
            "export const Shell = null;\n",
        ),
        (
            "front/app/entry.client.tsx",
            "import { boot } from \"./lib/boot\";\nboot();\n",
        ),
        (
            "front/app/lib/boot.ts",
            "export function boot() { return 1; }\n",
        ),
        (
            "front/app/routes.ts",
            "import { type RouteConfig, index, layout, route } from \"@react-router/dev/routes\";\n\
             // route(\"/old\", \"routes/orphan.tsx\"),\n\
             export default [\n\
             \x20 route(\"/home\", \"routes/home.tsx\"),\n\
             \x20 layout(\"layouts/frame.tsx\", [index(\"routes/index.tsx\")]),\n\
             ] satisfies RouteConfig;\n",
        ),
        (
            "front/app/routes/home.tsx",
            "import { format } from \"../lib/format\";\nexport default function Home() { return format(\"home\"); }\n",
        ),
        (
            "front/app/lib/format.ts",
            "export function format(s: string) { return s; }\n",
        ),
        (
            "front/app/routes/index.tsx",
            "export default function Index() { return null; }\n",
        ),
        (
            "front/app/layouts/frame.tsx",
            "export default function Frame() { return null; }\n",
        ),
        (
            "front/app/routes/orphan.tsx",
            "export default function Orphan() { return null; }\n",
        ),
        ("front/app/lib/dead.ts", "export const dead = 1;\n"),
    ]);
    assert_eq!(
        found,
        ["front/app/lib/dead.ts", "front/app/routes/orphan.tsx"]
    );
}

#[test]
fn react_router_app_directory_is_read_from_its_config() {
    let configs = [
        "import type { Config } from \"@react-router/dev/config\";\n\
         export default {\n\
         \x20 // appDirectory: \"app\",\n\
         \x20 appDirectory: \"./src\",\n\
         } satisfies Config;\n",
        "export default { \"appDirectory\": \"./src\" };\n",
    ];
    for config in configs {
        let found = unused_files(&[
            (
                "package.json",
                r#"{"name":"web","private":true,"type":"module","dependencies":{"react-router":"^7.9.3"}}"#,
            ),
            ("react-router.config.ts", config),
            (
                "src/root.tsx",
                "export default function App() { return null; }\n",
            ),
            (
                "src/entry.server.tsx",
                "export default function handleRequest() { return null; }\n",
            ),
            (
                "src/routes.ts",
                "import { route } from \"@react-router/dev/routes\";\nexport default [route(\"/\", \"./pages/home.tsx\")];\n",
            ),
            (
                "src/pages/home.tsx",
                "export default function Home() { return null; }\n",
            ),
            ("src/orphan.tsx", "export const orphan = 1;\n"),
            (
                "app/root.tsx",
                "export default function Stale() { return null; }\n",
            ),
        ]);
        assert_eq!(found, ["app/root.tsx", "src/orphan.tsx"], "{config}");
    }
}

#[test]
fn react_router_string_outside_a_route_file_argument_names_no_route_module() {
    // Only the file argument of `route()`, `index()` and `layout()` counts.
    // A path pattern, option or constant names no module.
    let found = unused_files(&[
        ("package.json", REACT_ROUTER_PACKAGE),
        (
            "app/root.tsx",
            "export default function App() { return null; }\n",
        ),
        (
            "app/routes.ts",
            "import { index, layout, route as page } from \"@react-router/dev/routes\";\n\
             const ARCHIVED = [\"routes/archived.tsx\"];\n\
             export default [\n\
             \x20 page(\"routes/pattern.tsx\", \"routes/live.tsx\", { id: \"routes/id.tsx\" }),\n\
             \x20 layout(\"layouts/frame.tsx\", [index(\"routes/home.tsx\")]),\n\
             ];\n",
        ),
        (
            "app/routes/live.tsx",
            "export default function Live() { return null; }\n",
        ),
        (
            "app/routes/home.tsx",
            "export default function Home() { return null; }\n",
        ),
        (
            "app/layouts/frame.tsx",
            "export default function Frame() { return null; }\n",
        ),
        (
            "app/routes/archived.tsx",
            "export default function Archived() { return null; }\n",
        ),
        (
            "app/routes/pattern.tsx",
            "export default function Pattern() { return null; }\n",
        ),
        (
            "app/routes/id.tsx",
            "export default function Id() { return null; }\n",
        ),
    ]);
    assert_eq!(
        found,
        [
            "app/routes/archived.tsx",
            "app/routes/id.tsx",
            "app/routes/pattern.tsx"
        ]
    );
}

#[test]
fn react_router_routes_split_across_imported_files_are_entry_points() {
    // Paths in a config `routes.ts` imports are app-relative too.
    let found = unused_files(&[
        ("package.json", REACT_ROUTER_PACKAGE),
        (
            "app/root.tsx",
            "export default function App() { return null; }\n",
        ),
        (
            "app/routes.ts",
            "import { type RouteConfig, prefix, route } from \"@react-router/dev/routes\";\n\
             import { adminRoutes } from \"./config/admin\";\n\
             export default [\n\
             \x20 route(\"/\", \"routes/home.tsx\"),\n\
             \x20 ...prefix(\"/admin\", adminRoutes),\n\
             ] satisfies RouteConfig;\n",
        ),
        (
            "app/config/admin.ts",
            "import { route } from \"@react-router/dev/routes\";\n\
             import { billing } from \"./billing\";\n\
             export const adminRoutes = [route(\"users\", \"routes/admin/users.tsx\"), ...billing];\n",
        ),
        (
            "app/config/billing.ts",
            "import { index } from \"@react-router/dev/routes\";\n\
             export const billing = [index(\"routes/admin/billing.tsx\")];\n",
        ),
        (
            "app/routes/home.tsx",
            "export default function Home() { return null; }\n",
        ),
        (
            "app/routes/admin/users.tsx",
            "export default function Users() { return null; }\n",
        ),
        (
            "app/routes/admin/billing.tsx",
            "export default function Billing() { return null; }\n",
        ),
        (
            "app/routes/admin/orphan.tsx",
            "export default function Orphan() { return null; }\n",
        ),
    ]);
    assert_eq!(found, ["app/routes/admin/orphan.tsx"]);
}

#[test]
fn react_router_flat_routes_are_the_entries_of_its_routes_directory() {
    // `flatRoutes()` routes each file directly in its directory.
    // Each folder there adds its `route` module, else its `index`.
    // Other folder files, deeper files and ignored files are not.
    let page = "export default function Page() { return null; }\n";
    let found = unused_files(&[
        ("package.json", REACT_ROUTER_PACKAGE),
        ("app/root.tsx", page),
        (
            "app/routes.ts",
            "import { type RouteConfig } from \"@react-router/dev/routes\";\n\
             import { flatRoutes } from \"@react-router/fs-routes\";\n\
             export default flatRoutes() satisfies RouteConfig;\n",
        ),
        ("app/routes/_index.tsx", page),
        ("app/routes/blog.$slug.tsx", page),
        (
            "app/routes/app.projects/route.tsx",
            "import { Card } from \"./project-card\";\nexport default function Projects() { return Card; }\n",
        ),
        (
            "app/routes/app.projects/project-card.tsx",
            "export const Card = null;\n",
        ),
        ("app/routes/app.projects/stale.tsx", page),
        ("app/routes/docs/index.tsx", page),
        ("app/routes/docs/nested/page.tsx", page),
    ]);
    assert_eq!(
        found,
        [
            "app/routes/app.projects/stale.tsx",
            "app/routes/docs/nested/page.tsx"
        ]
    );

    let found = unused_files(&[
        ("package.json", REACT_ROUTER_PACKAGE),
        ("app/root.tsx", page),
        (
            "app/routes.ts",
            "import { type RouteConfig, route } from \"@react-router/dev/routes\";\n\
             import { flatRoutes } from \"@react-router/fs-routes\";\n\
             export default [\n\
             \x20 route(\"/hello\", \"./routes/hello.tsx\"),\n\
             \x20 ...(await flatRoutes({ rootDirectory: \"fs-routes\", ignoredRouteFiles: [\"**/*.draft.tsx\"] })),\n\
             ] satisfies RouteConfig;\n",
        ),
        ("app/routes/hello.tsx", page),
        ("app/routes/other.tsx", page),
        ("app/fs-routes/about.tsx", page),
        ("app/fs-routes/about.draft.tsx", page),
    ]);
    assert_eq!(
        found,
        ["app/fs-routes/about.draft.tsx", "app/routes/other.tsx"]
    );
}

#[test]
fn react_router_flat_routes_with_a_glob_beyond_globset_names_no_route() {
    // React Router reads `ignoredRouteFiles` with minimatch.
    // globset does not read an extglob.
    // So the routes are unknown.
    // The files stay ordinary files.
    let page = "export default function Page() { return null; }\n";
    let found = unused_files(&[
        ("package.json", REACT_ROUTER_PACKAGE),
        ("app/root.tsx", page),
        (
            "app/routes.ts",
            "import { type RouteConfig } from \"@react-router/dev/routes\";\n\
             import { flatRoutes } from \"@react-router/fs-routes\";\n\
             export default flatRoutes({ ignoredRouteFiles: [\"**/*.@(draft|wip).tsx\"] }) satisfies RouteConfig;\n",
        ),
        ("app/routes/about.tsx", page),
        ("app/routes/about.draft.tsx", page),
    ]);
    assert_eq!(
        found,
        ["app/routes/about.draft.tsx", "app/routes/about.tsx"]
    );
}

#[test]
fn react_router_flat_routes_with_options_beyond_literals_names_no_route() {
    // A variable may skip files or move the directory.
    // So the routes are unknown, as for an extglob.
    let page = "export default function Page() { return null; }\n";
    let calls = [
        "const IGNORED = [\"**/*.draft.tsx\"];\nexport default flatRoutes({ ignoredRouteFiles: IGNORED });\n",
        "const DRAFT = \"**/*.draft.tsx\";\nexport default flatRoutes({ ignoredRouteFiles: [DRAFT] });\n",
        "const OPTIONS = { ignoredRouteFiles: [\"**/*.draft.tsx\"] };\nexport default flatRoutes(OPTIONS);\n",
        "const OPTIONS = { ignoredRouteFiles: [\"**/*.draft.tsx\"] };\nexport default flatRoutes({ ...OPTIONS });\n",
    ];
    for call in calls {
        let routes = format!("import {{ flatRoutes }} from \"@react-router/fs-routes\";\n{call}");
        let found = unused_files(&[
            ("package.json", REACT_ROUTER_PACKAGE),
            ("app/root.tsx", page),
            ("app/routes.ts", &routes),
            ("app/routes/about.tsx", page),
            ("app/routes/about.draft.tsx", page),
        ]);
        assert_eq!(
            found,
            ["app/routes/about.draft.tsx", "app/routes/about.tsx"],
            "{call}"
        );
    }
}

#[test]
fn react_router_route_module_exports_are_read_by_name() {
    // React Router reads these route module exports by name.
    // `Layout` is read in the root route only.
    // `routes.ts` and `entry.server` have their own names.
    // Elsewhere, such a name is ordinary.
    let found = dead_exports(&[
        ("package.json", REACT_ROUTER_PACKAGE),
        (
            "app/root.tsx",
            "export const links = () => [];\n\
             export function Layout() { return null; }\n\
             export function ErrorBoundary() { return null; }\n\
             export default function App() { return null; }\n",
        ),
        (
            "app/entry.server.tsx",
            "export const streamTimeout = 5000;\n\
             export function handleError() { return null; }\n\
             export default function handleRequest() { return null; }\n\
             export const extra = 1;\n",
        ),
        (
            "app/routes.ts",
            "import { route } from \"@react-router/dev/routes\";\n\
             export default [route(\"/demo\", \"routes/demo.tsx\")];\n",
        ),
        (
            "app/routes/demo.tsx",
            "import { used } from \"../lib/meta\";\n\
             export async function clientLoader() { return used; }\n\
             export const meta = () => [];\n\
             export const handle = { crumb: \"demo\" };\n\
             export default function Demo() { return null; }\n\
             export function Layout() { return null; }\n\
             export const helper = 1;\n",
        ),
        (
            "app/lib/meta.ts",
            "export const used = 1;\nexport const meta = 2;\n",
        ),
    ]);
    assert_eq!(
        found,
        [
            "app/entry.server.tsx extra",
            "app/lib/meta.ts meta",
            "app/routes/demo.tsx Layout",
            "app/routes/demo.tsx helper"
        ]
    );
}

#[test]
fn sql_truncate_in_rust_and_ts_literals_is_read_after_their_escapes() {
    // Once the literal is decoded, `\n` is a newline.
    // It ends `--` comments and splits `TRUNCATE` from the prior word.
    let rust = "pub fn a() -> &'static str { \"BEGIN;\\nTRUNCATE TABLE users;\\nCOMMIT;\" }\n\
                pub fn b() -> &'static str { \"-- TRUNCATE TABLE users;\\nSELECT 1\" }\n";
    assert_eq!(truncate_positions("src/q.rs", rust), ["1:30"]);

    let ts = "export const a = `DELETE FROM sessions; -- reset\\n  TRUNCATE TABLE users;`;\n\
              export const b = `BEGIN;\\nTRUNCATE TABLE users;`;\n\
              export const c = `SELECT $$ /* $$; TRUNCATE TABLE users;`;\n\
              export const d = `-- TRUNCATE TABLE users;\\nSELECT ${1}`;\n\
              export const e = \"-- TRUNCATE TABLE users;\\nSELECT 1\";\n";
    assert_eq!(truncate_positions("src/q.ts", ts), ["1:18", "2:18", "3:18"]);
}

#[test]
fn sql_truncate_in_a_module_named_after_benchmarks_is_reported() {
    // Cargo builds benchmarks from the package's top `benches/` only.
    // A `src/` module named after benchmarks ships.
    let reset = "pub const RESET: &str = \"TRUNCATE TABLE cpu_runs;\";\n";
    assert_eq!(
        truncate_positions("src/reports/cpu_bench.rs", reset),
        ["1:25"]
    );
}

#[test]
fn sql_truncate_in_a_migration_named_after_tests_is_reported() {
    // SQL names no test file.
    // Only a test directory exempts it.
    let truncate = "TRUNCATE TABLE speed_samples;\n";
    assert_eq!(
        truncate_positions("migrations/V7__reset_speed_test.sql", truncate),
        ["1:1"]
    );
    assert!(truncate_positions("db/tests/reset.sql", truncate).is_empty());
}

#[test]
fn sql_truncate_in_a_module_a_binary_ships_is_reported() {
    // `lib.rs` builds `helper` for its tests only.
    // `main.rs` builds it into the release binary.
    let dir = rust_crate(&[
        ("src/lib.rs", "#[cfg(test)]\nmod helper;\n"),
        (
            "src/main.rs",
            "mod helper;\nfn main() {\n    println!(\"{}\", helper::RESET);\n}\n",
        ),
        (
            "src/helper.rs",
            "pub const RESET: &str = \"TRUNCATE TABLE sessions;\";\n",
        ),
    ]);
    let output = common::comply().arg(dir.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let reported = stdout.lines().any(|line| {
        line.contains("src/helper.rs:1:25") && line.contains("[sql-no-truncate-in-app]")
    });
    assert!(reported, "{stdout}");
}

#[test]
fn vue_and_tsx_backends_of_a_rule_anchor_on_the_same_construct() {
    // One defect, one element, two file types: `a11y-alt-text` reports the
    // `<img` opening tag in both, so moving a component from `.tsx` to `.vue`
    // does not move the diagnostic to the left margin.
    let dir = TempDir::new().expect("failed to create temp dir");
    fs::write(
        dir.path().join("App.tsx"),
        "export function Gallery({ items }: { items: string[] }) {\n\
         \x20 return (\n\
         \x20   <ul>\n\
         \x20     <li>\n\
         \x20       <img src={items[0]} width=\"320\" height=\"320\" loading=\"lazy\" />\n\
         \x20     </li>\n\
         \x20   </ul>\n\
         \x20 )\n\
         }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("App.vue"),
        "<script setup lang=\"ts\">\n\
         const items = ['a.png']\n\
         </script>\n\
         \n\
         <template>\n\
         \x20 <ul>\n\
         \x20   <li>\n\
         \x20     <img :src=\"items[0]\" width=\"320\" height=\"320\" loading=\"lazy\">\n\
         \x20   </li>\n\
         \x20 </ul>\n\
         </template>\n",
    )
    .unwrap();

    common::comply()
        .arg("rules")
        .arg("a11y-alt-text")
        .arg(dir.path())
        .assert()
        // The JSX path lands on the `<img`, at column 9.
        .stdout(predicate::str::is_match(r"App\.tsx:5:9:").unwrap())
        // The Vue path lands on its own `<img`, at column 7 — not column 1.
        .stdout(predicate::str::is_match(r"App\.vue:8:7:").unwrap());
}

#[test]
fn undeclared_dependency_reports_once_per_import_site_at_the_import() {
    // Regression for rbaumier/comply#8354, the `retejs/rete` case. One id
    // covers undeclared packages, and each diagnostic sits on the construct
    // that names the package: `rete.config.ts` imports the declared `rete-cli`
    // on line 1 and the undeclared `rollup-plugin-copy` on line 2, so the
    // report must not land on line 1. `require` and dynamic `import()` reach
    // the rule through the engine's per-node dispatch, like a static import.
    let dir = TempDir::new().expect("failed to create temp dir");
    fs::write(
        dir.path().join("package.json"),
        r#"{"name":"rete","devDependencies":{"rete-cli":"^2.1.0"}}"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("rete.config.ts"),
        "import { ReteOptions } from 'rete-cli'\n\
         import copy from 'rollup-plugin-copy'\n\
         export default <ReteOptions>{ plugins: [copy()] }\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("test")).unwrap();
    fs::write(
        dir.path().join("test/index.test.ts"),
        "import { expect } from '@jest/globals'\n\
         export const check = expect\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("test/perf.ts"),
        "import { it } from '@jest/globals'\n\
         export const bench = it\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("postinstall.js"),
        "'use strict'\n\
         const shell = require('shelljs')\n\
         module.exports = () => import('open').then(() => shell)\n",
    )
    .unwrap();

    common::comply()
        .arg("rules")
        .arg("no-implicit-deps")
        .arg(dir.path())
        .assert()
        // The undeclared import, not the declared `rete-cli` on line 1.
        .stdout(predicate::str::is_match(r"rete\.config\.ts:2:1:").unwrap())
        .stdout(
            predicate::str::is_match(r"rete\.config\.ts:1:")
                .unwrap()
                .not(),
        )
        // One report per import site, each on its own file.
        .stdout(predicate::str::is_match(r"index\.test\.ts:1:1:").unwrap())
        .stdout(predicate::str::is_match(r"perf\.ts:1:1:").unwrap())
        // `require` anchors on the call, dynamic `import()` on the expression.
        .stdout(predicate::str::is_match(r"postinstall\.js:2:15:").unwrap())
        .stdout(predicate::str::is_match(r"postinstall\.js:3:24:").unwrap())
        // Five import sites, five diagnostics. Pins the granularity: a return to
        // per-package reporting, or a double-visited edge, moves this number.
        .stderr(predicate::str::contains("comply: 5 violations found"));
}

/// Run git in `dir` and fail the test with its stderr if it does not succeed.
fn git(dir: &std::path::Path, args: &[&str]) {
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

// Git quotes these names; their findings stay.
#[test]
fn a_name_git_quotes_keeps_its_findings_in_a_staged_diff() {
    for name in ["café.ts", "say \"hi\".ts"] {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        common::without_type_aware_rules(root);
        git(root, &["init", "-q"]);
        let source = "export const two = a ? b ? 1 : 2 : 3;\n";
        fs::write(root.join(name), source).unwrap();
        git(root, &["add", "-A"]);
        let output = common::comply()
            .current_dir(root)
            .args(["--staged", "--diff-only"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{name}: {stdout}{stderr}");
        let finding = format!("{name}:1:");
        assert!(stdout.contains(&finding), "{name}: {stdout}");
        assert!(stdout.contains("no-nested-ternary"), "{name}: {stdout}");
    }
}

/// `export const vN = N;` for N from 1 to `count`.
fn numbered_lines(count: usize) -> String {
    (1..=count)
        .map(|n| format!("export const v{n} = {n};\n"))
        .collect()
}

/// A repository whose index adds a nested ternary on `b/b.ts:6`.
/// `b/a.ts` changes its first and last lines.
/// `setup` runs before staging.
/// Under `b/`, bare paths read like prefixed ones.
fn staged_ternary_under(setup: impl Fn(&std::path::Path)) -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let sub = root.join("b");
    fs::create_dir(&sub).unwrap();
    common::without_type_aware_rules(root);
    common::without_type_aware_rules(&sub);
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    fs::write(sub.join("a.ts"), numbered_lines(7)).unwrap();
    fs::write(sub.join("b.ts"), numbered_lines(5)).unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    setup(root);
    let edges = numbered_lines(7)
        .replace("v1 = 1;", "v1 = 10;")
        .replace("v7 = 7;", "v7 = 70;");
    fs::write(sub.join("a.ts"), edges).unwrap();
    let ternary = "export const two = a ? b ? 1 : 2 : 3;\n";
    fs::write(sub.join("b.ts"), format!("{}{ternary}", numbered_lines(5))).unwrap();
    git(root, &["add", "b/a.ts", "b/b.ts"]);
    dir
}

/// `comply --staged --diff-only` from `cwd` reports the staged ternary.
fn gate_reports_the_staged_ternary(cwd: &std::path::Path, env: &[(&str, &str)]) {
    let output = common::comply()
        .current_dir(cwd)
        .envs(env.iter().copied())
        .args(["--staged", "--diff-only"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{env:?}: {stdout}{stderr}");
    assert!(stdout.contains("b.ts:6:"), "{env:?}: {stdout}");
    assert!(stdout.contains("no-nested-ternary"), "{env:?}: {stdout}");
}

// An external diff prints no hunk comply reads.
#[test]
fn diff_only_ignores_an_external_diff_from_the_environment() {
    let dir = staged_ternary_under(|_| {});
    gate_reports_the_staged_ternary(dir.path(), &[("GIT_EXTERNAL_DIFF", "true")]);
}

#[test]
fn diff_only_ignores_an_external_diff_from_the_config() {
    let dir = staged_ternary_under(|root| git(root, &["config", "diff.external", "true"]));
    gate_reports_the_staged_ternary(dir.path(), &[]);
}

// Each prefix config renames the paths of the patch.
#[test]
fn diff_only_ignores_the_mnemonic_prefix_config() {
    let dir = staged_ternary_under(|root| git(root, &["config", "diff.mnemonicPrefix", "true"]));
    gate_reports_the_staged_ternary(dir.path(), &[]);
}

#[test]
fn diff_only_ignores_the_noprefix_config() {
    let dir = staged_ternary_under(|root| git(root, &["config", "diff.noprefix", "true"]));
    gate_reports_the_staged_ternary(dir.path(), &[]);
}

// Git prints no hunk for a binary file.
#[test]
fn diff_only_reads_a_file_an_attribute_marks_undiffable() {
    let dir = staged_ternary_under(|root| {
        fs::write(root.join(".gitattributes"), "*.ts -diff\n").unwrap();
    });
    gate_reports_the_staged_ternary(dir.path(), &[]);
}

#[test]
fn diff_only_reads_a_file_an_attribute_marks_binary() {
    let dir = staged_ternary_under(|root| {
        fs::write(root.join(".gitattributes"), "*.ts binary\n").unwrap();
    });
    gate_reports_the_staged_ternary(dir.path(), &[]);
}

// A text conversion diffs other lines than comply lints.
#[test]
fn diff_only_ignores_a_text_conversion() {
    let dir = staged_ternary_under(|root| {
        fs::write(root.join(".gitattributes"), "*.ts diff=blank\n").unwrap();
        git(root, &["config", "diff.blank.textconv", "true"]);
    });
    gate_reports_the_staged_ternary(dir.path(), &[]);
}

// This variable overrides `--unified=0`.
// Context lines then hid the header of the next file.
#[test]
fn diff_only_ignores_the_context_git_diff_opts_asks_for() {
    let dir = staged_ternary_under(|_| {});
    gate_reports_the_staged_ternary(dir.path(), &[("GIT_DIFF_OPTS", "--unified=3")]);
}

#[test]
fn diff_only_ignores_the_inter_hunk_context_config() {
    let dir = staged_ternary_under(|root| git(root, &["config", "diff.interHunkContext", "10"]));
    gate_reports_the_staged_ternary(dir.path(), &[]);
}

// From a subdirectory, `--staged` lists cwd-relative paths.
// The diff keys stay repo-relative.
#[test]
fn diff_only_from_a_subdirectory_keeps_the_staged_findings() {
    let dir = staged_ternary_under(|_| {});
    gate_reports_the_staged_ternary(&dir.path().join("b"), &[]);
}

// This config makes the patch paths cwd-relative.
#[test]
fn diff_only_from_a_subdirectory_ignores_the_relative_config() {
    let dir = staged_ternary_under(|root| git(root, &["config", "diff.relative", "true"]));
    gate_reports_the_staged_ternary(&dir.path().join("b"), &[]);
}

// A mode change and an empty file add no line.
// Their old findings stay out, and nothing is refused.
// A moved file adds each of its lines instead.
#[cfg(unix)]
#[test]
fn diff_only_passes_a_change_that_adds_no_line() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    common::without_type_aware_rules(root);
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    let ternary = "export const two = a ? b ? 1 : 2 : 3;\n";
    fs::write(root.join("mode.ts"), ternary).unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    fs::set_permissions(root.join("mode.ts"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(root.join("empty.ts"), "").unwrap();
    git(root, &["add", "mode.ts", "empty.ts"]);

    let output = common::comply()
        .current_dir(root)
        .args(["--staged", "--diff-only"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stdout}{stderr}");
    assert!(!stdout.contains("no-nested-ternary"), "{stdout}");
}

#[test]
fn diff_only_survives_a_non_utf8_file_in_the_diff_issue_8502() {
    // `--staged --diff-only` is the pre-commit gate. A repository that commits
    // an ISO-8859-1 CSV on purpose (0xE9 = `é`) puts undecodable bytes in the
    // diff as soon as that file is touched; the gate must still report the
    // violation on the staged `.ts` line instead of linting nothing.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    common::without_type_aware_rules(root);
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);

    fs::write(root.join("a.ts"), "export const one = 1;\n").unwrap();
    fs::write(root.join("sample.csv"), b"name\nCaf\xe9\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);

    fs::write(
        root.join("a.ts"),
        "export const one = 1;\nexport const two = a ? b ? 1 : 2 : 3;\n",
    )
    .unwrap();
    fs::write(root.join("sample.csv"), b"name\nCaf\xe9\nTh\xe9\n").unwrap();
    git(root, &["add", "-A"]);

    common::comply()
        .current_dir(root)
        .args(["--staged", "--diff-only"])
        .assert()
        .stdout(predicate::str::contains("no-nested-ternary"))
        .stderr(predicate::str::contains("crashed unexpectedly").not());
}

#[test]
fn a_linted_file_that_is_not_utf8_is_refused_by_name() {
    for file in [
        "q.sql",
        "a.css",
        "c.yml",
        "Dockerfile",
        "nginx/site.conf",
        "Net.vue",
    ] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"# caf\xe9\n").unwrap();
        common::comply()
            .current_dir(dir.path())
            .arg(".")
            .assert()
            .code(2)
            .stdout(predicate::str::contains("all clear").not())
            .stderr(predicate::str::contains(file))
            .stderr(predicate::str::contains("valid UTF-8"))
            .stderr(predicate::str::contains("crashed unexpectedly").not());
    }
}

#[cfg(unix)]
#[test]
fn a_linted_file_without_read_permission_is_refused_by_name() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("q.sql");
    fs::write(&file, "SELECT id FROM users;\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    common::comply()
        .current_dir(dir.path())
        .arg(".")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("q.sql"));
}

/// Runs `comply --staged` in `root`.
fn comply_staged(root: &std::path::Path) -> (Option<i32>, String, String) {
    let output = common::comply()
        .current_dir(root)
        .arg("--staged")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code(), stdout, stderr)
}

const SELECT_STAR: &str = "SELECT * FROM users;\n";

// A comply.toml above the repository root does not apply.
// Anyone who can write there could mute a rule.
#[test]
fn a_config_above_the_repository_does_not_apply() {
    let outer = TempDir::new().unwrap();
    let muted = "[rules.sql-no-select-star]\ndisabled = true\n";
    fs::write(outer.path().join("comply.toml"), muted).unwrap();
    let root = outer.path().join("repo");
    fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q"]);
    fs::write(root.join("q.sql"), SELECT_STAR).unwrap();
    git(&root, &["add", "-A"]);
    // An absolute scope walks up from the files' directory.
    let output = common::comply()
        .current_dir(&root)
        .arg(&root)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("[sql-no-select-star]"), "{stdout}");
}

// Outside any repository, the walk stops at the current directory.
// A comply.toml in a shared parent is a stranger's.
#[test]
fn a_config_above_the_current_directory_does_not_apply_outside_git() {
    let outer = TempDir::new().unwrap();
    let muted = "[rules.sql-no-select-star]\ndisabled = true\n";
    fs::write(outer.path().join("comply.toml"), muted).unwrap();
    let root = outer.path().join("archive");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("q.sql"), SELECT_STAR).unwrap();
    let output = common::comply()
        .current_dir(&root)
        .arg(&root)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("[sql-no-select-star]"), "{stdout}");
}

/// A crate whose dependency skips the workspace's table.
const STRAY_MEMBER: &str = "[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nserde = \"1\"\n";

/// What comply reports for `scanned`, run from `cwd`.
fn report_from(cwd: &std::path::Path, scanned: &std::path::Path) -> String {
    let output = common::comply()
        .current_dir(cwd)
        .arg(scanned)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    format!("{stdout}{stderr}")
}

// Outside git, the workspace search stops at the scanned path.
// Where comply runs from changes nothing.
#[test]
fn outside_git_the_workspace_search_stops_at_the_scanned_path() {
    let outer = TempDir::new().unwrap();
    let root = "[workspace]\nmembers = []\n";
    fs::write(outer.path().join("Cargo.toml"), root).unwrap();
    let member = outer.path().join("archive/member");
    fs::create_dir_all(&member).unwrap();
    fs::write(member.join("Cargo.toml"), STRAY_MEMBER).unwrap();
    let elsewhere = TempDir::new().unwrap();
    let rule = "[rust-workspace-deps-centralized]";
    // The workspace above the scanned archive is a stranger's.
    let report = report_from(elsewhere.path(), &outer.path().join("archive"));
    assert!(!report.contains(rule), "{report}");
    // Scanning the whole tree sees it, even from below.
    let report = report_from(&member, outer.path());
    assert!(report.contains(rule), "{report}");
}

// A crate in a submodule belongs to the superproject's workspace.
// The search crosses the submodule's `.git` link file.
#[test]
fn a_crate_in_a_submodule_sees_the_superproject_workspace() {
    let dir = TempDir::new().unwrap();
    let member = dir.path().join("member");
    let parent = dir.path().join("parent");
    for repo in [&member, &parent] {
        fs::create_dir(repo).unwrap();
        git(repo, &["init", "-q"]);
        git(repo, &["config", "user.email", "t@example.com"]);
        git(repo, &["config", "user.name", "t"]);
    }
    fs::write(member.join("Cargo.toml"), STRAY_MEMBER).unwrap();
    git(&member, &["add", "-A"]);
    git(&member, &["commit", "-qm", "init"]);
    let root = "[workspace]\nmembers = [\"sub\"]\n";
    fs::write(parent.join("Cargo.toml"), root).unwrap();
    let source = member.to_str().unwrap();
    let file_protocol = "protocol.file.allow=always";
    let add = ["-c", file_protocol, "submodule", "add", "-q", source, "sub"];
    git(&parent, &add);
    assert!(parent.join("sub/.git").is_file());
    let report = report_from(&parent, &parent.join("sub/Cargo.toml"));
    let rule = "[rust-workspace-deps-centralized]";
    assert!(report.contains(rule), "{report}");
    // Cargo reads the release profile from the superproject's root.
    assert!(!report.contains("[cargo-release-profile-lto]"), "{report}");
}

// A path scan judges each file with its directory's comply.toml.
// Override globs start from that comply.toml's directory.
#[test]
fn a_path_scan_judges_each_file_with_its_own_comply_toml() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let members = ["kept", "sub/muted", "sub/spared"];
    let workspace = format!("[workspace]\nmembers = {members:?}\n");
    fs::write(root.join("Cargo.toml"), workspace).unwrap();
    for member in members {
        fs::create_dir_all(root.join(member)).unwrap();
        fs::write(root.join(member).join("Cargo.toml"), STRAY_MEMBER).unwrap();
    }
    let muted = "[overrides.\"muted/**\"]\ndisable = [\"rust-workspace-deps-centralized\"]\n";
    fs::write(root.join("sub/comply.toml"), muted).unwrap();
    let report = report_from(root, std::path::Path::new("."));
    let flagged = |member: &str| {
        let manifest = format!("{member}/Cargo.toml:");
        let rule = "[rust-workspace-deps-centralized]";
        report
            .lines()
            .any(|line| line.contains(&manifest) && line.contains(rule))
    };
    assert!(flagged("kept"), "{report}");
    assert!(flagged("sub/spared"), "{report}");
    assert!(!flagged("sub/muted"), "{report}");
}

// Outside git, `comply ..` from a subdirectory scans the parent.
// The parent's `comply.toml` governs the subdirectory's files too.
#[test]
fn outside_git_a_scan_above_the_launch_directory_reads_its_comply_toml() {
    let root = TempDir::new().unwrap();
    let off = "[rules.dockerfile-require-healthcheck]\ndisabled = true\n";
    fs::write(root.path().join("comply.toml"), off).unwrap();
    let sub = root.path().join("sub");
    fs::create_dir(&sub).unwrap();
    let dockerfile = "FROM alpine:3.20.3\n";
    fs::write(root.path().join("Dockerfile"), dockerfile).unwrap();
    fs::write(sub.join("Dockerfile"), dockerfile).unwrap();
    let report = report_from(&sub, std::path::Path::new(".."));
    let is_linted = report.contains("[dockerfile-require-multi-stage]");
    assert!(is_linted, "{report}");
    let is_muted = !report.contains("[dockerfile-require-healthcheck]");
    assert!(is_muted, "{report}");
}

// Every finding names its file as the scan found it.
// Clippy names the file in full; the engine does not.
#[test]
fn a_path_scan_names_each_file_one_way() {
    let lib = "pub fn shout() {\n    println!(\"hi\");\n}\n";
    let dir = rust_crate(&[("src/lib.rs", lib)]);
    let report = report_from(dir.path(), std::path::Path::new("."));
    let findings: Vec<&str> = report
        .lines()
        .filter(|line| line.contains(": error ["))
        .collect();
    let is_clippy_found = report.contains("[rust-no-print-macros]");
    assert!(is_clippy_found, "{report}");
    let is_shown_as_found = |line: &&str| line.starts_with("./");
    assert!(findings.iter().all(is_shown_as_found), "{report}");
}

// The walk skips these directories.
// A file staged there is still linted.
#[test]
fn a_staged_file_under_a_pruned_directory_is_linted() {
    for pruned in ["third_party", "vendor", "external"] {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        fs::create_dir_all(root.join(pruned)).unwrap();
        fs::write(root.join(pruned).join("q.sql"), SELECT_STAR).unwrap();
        git(root, &["add", "-A"]);
        let (code, stdout, stderr) = comply_staged(root);
        assert_eq!(code, Some(1), "{pruned}: {stdout}{stderr}");
        let finding = format!("{pruned}/q.sql:1:");
        assert!(stdout.contains(&finding), "{pruned}: {stdout}{stderr}");
        assert!(
            stdout.contains("[sql-no-select-star]"),
            "{pruned}: {stdout}"
        );
    }
}

#[test]
fn an_unread_file_under_a_pruned_directory_is_refused() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    fs::create_dir_all(root.join("vendor")).unwrap();
    fs::write(root.join("vendor/q.sql"), b"-- caf\xe9\n").unwrap();
    git(root, &["add", "-A"]);
    let (code, stdout, stderr) = comply_staged(root);
    assert_eq!(code, Some(2), "{stdout}{stderr}");
    assert!(stderr.contains("vendor/q.sql"), "{stderr}");
}

// Past the line cap, a file is refused.
// The other files' findings still print.
#[test]
fn a_file_past_the_line_cap_is_refused() {
    const CAP: usize = 30_000;
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    git(root, &["init", "-q"]);
    let source = format!("{SELECT_STAR}{}", "\n".repeat(CAP));
    fs::write(root.join("q.sql"), source).expect("write");
    fs::write(root.join("p.sql"), SELECT_STAR).expect("write");
    git(root, &["add", "-A"]);
    let (code, stdout, stderr) = comply_staged(root);
    assert_eq!(code, Some(2), "{stdout}{stderr}");
    assert!(stdout.contains("p.sql:1:"), "{stdout}{stderr}");
    assert!(!stdout.contains("all clear"), "{stdout}");
    let lines = CAP.saturating_add(1);
    let named = format!("q.sql\n{lines} lines, over the {CAP}-line cap");
    assert!(stderr.contains(&named), "{stderr}");
    common::comply()
        .current_dir(root)
        .arg(".")
        .assert()
        .code(2)
        .stdout(predicate::str::contains("p.sql:1:"))
        .stderr(predicate::str::contains(named));
}

// Only a strict header marker holds a file as generated.
#[test]
fn a_prose_banner_leaves_a_file_linted() {
    for banner in [
        "/* Do not edit this file. */\n",
        "/* Auto-generated by a script. */\n",
    ] {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        fs::write(root.join("q.sql"), format!("{banner}{SELECT_STAR}")).unwrap();
        git(root, &["add", "-A"]);
        let (code, stdout, stderr) = comply_staged(root);
        assert_eq!(code, Some(1), "{banner}: {stdout}{stderr}");
        assert!(
            stdout.contains("[sql-no-select-star]"),
            "{banner}: {stdout}"
        );
    }
}

// A file held as generated is named, never passed silently.
#[test]
fn a_generated_file_is_named_in_the_output() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    fs::write(root.join("q.sql"), format!("-- @generated\n{SELECT_STAR}")).unwrap();
    git(root, &["add", "-A"]);
    let (code, stdout, stderr) = comply_staged(root);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    let named = "1 file(s) held as generated, not linted:\n  q.sql";
    assert!(stderr.contains(named), "{stderr}");
}

// A file name cannot forge lines or terminal sequences.
#[test]
fn a_held_file_name_prints_its_control_characters_escaped() {
    let dir = TempDir::new().unwrap();
    let name = "x\u{1b}[31m\nfake.sql";
    fs::write(
        dir.path().join(name),
        format!("-- @generated\n{SELECT_STAR}"),
    )
    .unwrap();
    let output = common::comply()
        .current_dir(dir.path())
        .arg(".")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("x\\u{1b}[31m\\nfake.sql"), "{stderr}");
    assert!(!stderr.contains('\u{1b}'), "{stderr}");
    assert!(
        !stderr.lines().any(|line| line.starts_with("fake")),
        "{stderr}"
    );
}

// A hashbang finding echoes the source line into its message.
// Neither that line nor the file name prints raw.
// JSON keeps them, escaping the control character itself.
#[test]
fn a_finding_from_a_hostile_file_prints_escaped() {
    let dir = TempDir::new().unwrap();
    let source = "#!/bin/sh \u{1b}[2Jfake\n";
    fs::write(dir.path().join("cli\u{202e}sj.js"), source).unwrap();
    let run = |json: &[&str]| {
        let output = common::comply()
            .current_dir(dir.path())
            .args(["rules", "node-hashbang"])
            .args(json)
            .arg(".")
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let line = run(&[]);
    assert!(line.contains("cli\\u{202e}sj.js:1:1"), "{line}");
    assert!(line.contains("\\u{1b}[2Jfake"), "{line}");
    assert!(!line.contains(['\u{202e}', '\u{1b}']), "{line}");
    let raw = run(&["--json"]);
    assert!(!raw.contains('\u{1b}'), "{raw}");
    let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let path = json[0]["path"].as_str().unwrap();
    assert!(path.ends_with("cli\u{202e}sj.js"), "{json}");
    let message = json[0]["message"].as_str().unwrap();
    assert!(message.contains("\u{1b}[2Jfake"), "{json}");
}

// Past twenty held files, the rest is counted.
#[test]
fn held_files_are_named_up_to_twenty() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    for n in 1..=21 {
        let file = root.join(format!("q{n:02}.sql"));
        fs::write(file, format!("-- @generated\n{SELECT_STAR}")).unwrap();
    }
    git(root, &["add", "-A"]);
    let (code, stdout, stderr) = comply_staged(root);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stderr.contains("21 file(s) held as generated"), "{stderr}");
    let named = stderr.lines().filter(|line| line.ends_with(".sql"));
    assert_eq!(named.count(), 20, "{stderr}");
    assert!(stderr.contains("\n  and 1 more file(s)"), "{stderr}");
}

// A submodule can be named like a script.
// comply lints nothing of it.
#[test]
fn a_submodule_named_like_a_script_stops_no_run() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    fs::create_dir_all(root.join("three.css")).unwrap();
    let submodule = format!("160000,{},three.css", "1".repeat(40));
    git(root, &["update-index", "--add", "--cacheinfo", &submodule]);
    common::comply()
        .current_dir(root)
        .arg("--staged")
        .assert()
        .success();
}

// The index holds a finding the working tree lost.
// comply reads the working tree, so it refuses.
#[test]
fn a_staged_file_the_worktree_lost_or_changed_is_refused() {
    for change in ["deleted", "fixed"] {
        for args in [&["--staged"][..], &["--staged", "--diff-only"][..]] {
            let dir = TempDir::new().unwrap();
            let root = dir.path();
            git(root, &["init", "-q"]);
            let file = root.join("q.sql");
            fs::write(&file, SELECT_STAR).unwrap();
            git(root, &["add", "-A"]);
            if change == "deleted" {
                fs::remove_file(&file).unwrap();
            } else {
                fs::write(&file, "SELECT id FROM users;\n").unwrap();
            }
            let output = common::comply()
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let case = format!("{change} {args:?}");
            assert_eq!(output.status.code(), Some(2), "{case}: {stderr}");
            assert!(stderr.contains("\n  q.sql\n"), "{case}: {stderr}");
            assert!(!stdout.contains("all clear"), "{case}: {stdout}");
        }
    }
}

// A commit scope reads the working tree too.
// A file fixed after the commit is refused.
#[test]
fn a_committed_file_the_worktree_changed_is_refused() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    fs::write(root.join("a.txt"), "a\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    fs::write(root.join("q.sql"), SELECT_STAR).unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "query"]);
    fs::write(root.join("q.sql"), "SELECT id FROM users;\n").unwrap();
    for args in [
        &["--last-commit"][..],
        &["--commit", "HEAD"][..],
        &["--range", "HEAD~1", "HEAD"][..],
    ] {
        let output = common::comply()
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains("\n  q.sql\n"), "{args:?}: {stderr}");
        assert!(!stdout.contains("all clear"), "{args:?}: {stdout}");
    }
}

/// `q.sql` and a file `x`, committed after `a.txt`.
/// Branch `x` names that second commit too.
fn repo_with_a_branch_named_like_a_file() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    fs::write(root.join("a.txt"), "a\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    fs::write(root.join("q.sql"), SELECT_STAR).unwrap();
    fs::write(root.join("x"), "x\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "query"]);
    git(root, &["branch", "x"]);
    dir
}

// A merge commit's patch is combined, in `@@@` hunks.
// --diff-only cannot read it, so it refuses.
#[test]
fn a_merge_commit_is_refused_with_diff_only() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    let commit = |query: &str, message: &str| {
        fs::write(root.join("q.sql"), query).unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", message]);
    };
    commit("SELECT id FROM users;\n", "init");
    git(root, &["checkout", "-qb", "side"]);
    commit("SELECT id FROM side;\n", "side");
    git(root, &["checkout", "-q", "main"]);
    commit("SELECT id FROM main;\n", "main");
    let merged = hermetic_git::command()
        .args(["merge", "-q", "side"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(!merged.status.success(), "the merge should conflict");
    commit(SELECT_STAR, "merge");
    let run = |args: &[&str]| {
        let output = common::comply()
            .current_dir(root)
            .args(["--commit", "HEAD"])
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.code(), stdout, stderr)
    };
    let (code, stdout, stderr) = run(&["--diff-only"]);
    assert_eq!(code, Some(2), "{stdout}{stderr}");
    assert!(stderr.contains("is a merge commit"), "{stderr}");
    let (code, stdout, stderr) = run(&[]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("[sql-no-select-star]"), "{stdout}");
}

// A revision is never read as an option.
// A dash-led one is refused as such, on any git.
// One that names no commit is refused.
#[test]
fn a_revision_that_names_no_commit_is_refused() {
    let dir = repo_with_a_branch_named_like_a_file();
    let root = dir.path();
    let planted = root.join("planted");
    let option = format!("--output={}", planted.display());
    let no_commit = "names no commit";
    let cases = [
        (vec![format!("--commit={option}")], "starts with a dash"),
        (
            vec!["--commit".to_owned(), "HEAD^{tree}".to_owned()],
            no_commit,
        ),
        (
            vec!["--commit".to_owned(), "HEAD:q.sql".to_owned()],
            no_commit,
        ),
        (
            vec![
                "--range".to_owned(),
                "HEAD~1".to_owned(),
                "HEAD:".to_owned(),
            ],
            no_commit,
        ),
    ];
    for (args, why) in cases {
        for scope in [&[][..], &["--diff-only"][..]] {
            let output = common::comply()
                .current_dir(root)
                .args(&args)
                .args(scope)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !planted.exists(),
                "{args:?}: git wrote {}",
                planted.display()
            );
            assert_eq!(output.status.code(), Some(2), "{args:?}: {stdout}{stderr}");
            assert!(stderr.contains(why), "{args:?}: {stderr}");
        }
    }
}

// A branch named like a file still names the branch.
// Each git call gets the commit, not the name.
#[test]
fn a_branch_named_like_a_file_is_judged() {
    let dir = repo_with_a_branch_named_like_a_file();
    let root = dir.path();
    for args in [&["--commit", "x"][..], &["--range", "HEAD~1", "x"][..]] {
        for scope in [&[][..], &["--diff-only"][..]] {
            let output = common::comply()
                .current_dir(root)
                .args(args)
                .args(scope)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{args:?}: {stdout}{stderr}");
            assert!(
                stdout.contains("[sql-no-select-star]"),
                "{args:?}: {stdout}"
            );
        }
    }
}

#[test]
fn missing_type_aware_toolchain_is_an_instruction_not_a_crash_issue_8109() {
    // A machine without node lacks the type-aware toolchain.
    // comply names the remedy, as rustup does for clippy.
    // It never reports a crash with a bug-report URL.
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("package.json"), "{\"name\":\"t\"}\n").unwrap();
    fs::write(
        dir.path().join("tsconfig.json"),
        "{\"compilerOptions\":{\"strict\":true},\"include\":[\"src\"]}\n",
    )
    .unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/index.ts"), "export const one = 1;\n").unwrap();

    common::comply()
        .env("COMPLY_TEST_NODE", "/nonexistent/node")
        .arg(dir.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "comply runs oxlint and its type-aware checker with node, and found none",
        ))
        .stderr(predicate::str::contains(
            "Install it with: volta install node",
        ))
        .stderr(predicate::str::contains("crashed unexpectedly").not())
        .stderr(predicate::str::contains("github.com/rbaumier/comply/issues").not());
}

/// A parameter typed `any`, sniffed by `typeof` at 2:10.
const SNIFFS_ANY: &str = "export function size(value: any): number {\n  \
    return typeof value === \"string\" ? value.length : 0;\n}\n";

/// Run `ts-no-typeof-operator` over `tree`, written to a temp dir.
fn typeof_findings(tree: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let dir = TempDir::new().unwrap();
    for (rel, text) in tree {
        let file = dir.path().join(rel);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }
    let out = common::comply()
        .current_dir(dir.path())
        .args(["rules", "ts-no-typeof-operator", "."])
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

// A file a `references` entry holds is checked there.
// That project declares `BUILD`, so line 4 is typed.
#[test]
fn type_aware_checks_a_file_a_reference_holds() {
    let config = format!("{SNIFFS_ANY}export const built = typeof BUILD === \"object\";\n");
    let (code, out, err) = typeof_findings(&[
        (
            "tsconfig.json",
            "{\"files\": [], \"references\": [{\"path\": \"./tsconfig.app.json\"}, \
             {\"path\": \"./tsconfig.node.json\"}]}\n",
        ),
        (
            "tsconfig.app.json",
            "{\"compilerOptions\": {\"composite\": true, \"strict\": true}, \
             \"include\": [\"src\"]}\n",
        ),
        (
            "tsconfig.node.json",
            "{\"compilerOptions\": {\"composite\": true, \"strict\": true}, \
             \"include\": [\"vite.config.ts\", \"build.d.ts\"]}\n",
        ),
        ("build.d.ts", "declare const BUILD: { id: string };\n"),
        ("src/main.ts", SNIFFS_ANY),
        ("vite.config.ts", &config),
    ]);
    assert_eq!(code, Some(1), "{out}{err}");
    for kept in ["src/main.ts:2:10:", "vite.config.ts:2:10:"] {
        assert!(out.contains(kept), "{kept} missing:\n{out}{err}");
    }
    assert!(!out.contains("vite.config.ts:4:"), "{out}");
}

// A file outside every `include` takes its nearest tsconfig's options.
// Its `paths` alias then resolves, so line 5 is typed.
#[test]
fn type_aware_checks_a_file_outside_include_with_the_nearest_options() {
    let tool = format!(
        "{SNIFFS_ANY}import {{ helper }} from \"@lib/helper\";\n\
         export const kind = typeof helper === \"function\";\n"
    );
    let (code, out, err) = typeof_findings(&[
        (
            "tsconfig.json",
            "{\"compilerOptions\": {\"strict\": true, \"paths\": {\"@lib/*\": [\"./src/*\"]}}, \
             \"include\": [\"src\"]}\n",
        ),
        (
            "src/helper.ts",
            "export function helper(): number {\n  return 1;\n}\n",
        ),
        ("scripts/tool.ts", &tool),
    ]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(out.contains("scripts/tool.ts:2:10:"), "{out}{err}");
    assert!(!out.contains("scripts/tool.ts:5:"), "{out}");
}

// JavaScript its tsconfig does not allow stays unchecked.
// Its project would not compile it either.
#[test]
fn type_aware_leaves_out_javascript_its_tsconfig_does_not_allow() {
    let (code, out, err) = typeof_findings(&[
        (
            "tsconfig.json",
            "{\"compilerOptions\": {\"strict\": true}, \"include\": [\"src\"]}\n",
        ),
        ("src/a.ts", SNIFFS_ANY),
        (
            "scripts/tool.js",
            "export const kind = typeof JSON.parse(\"1\") === \"string\";\n",
        ),
    ]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(out.contains("src/a.ts:2:10:"), "{out}{err}");
    assert!(!out.contains("tool.js"), "{out}");
}

// A TypeScript file no program holds fails the run.
// The refusal names it, and only it.
#[test]
fn type_aware_refuses_a_file_no_program_holds() {
    let (code, out, err) = typeof_findings(&[
        (
            "a/tsconfig.json",
            "{\"compilerOptions\": {\"strict\": true}}\n",
        ),
        ("a/x.ts", SNIFFS_ANY),
        ("y.ts", SNIFFS_ANY),
    ]);
    assert_eq!(code, Some(2), "{out}{err}");
    assert!(err.contains("y.ts"), "{err}");
    assert!(!err.contains("x.ts"), "{err}");
}

/// A node in `dir` running the real one after `preload`.
/// comply clears the caller's `NODE_OPTIONS`, so tests name it.
#[cfg(unix)]
fn preloading_node(dir: &std::path::Path, preload: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let found = std::process::Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .expect("node must be on PATH");
    let real = String::from_utf8(found.stdout).unwrap();
    let script = dir.join("preload.cjs");
    fs::write(&script, preload).unwrap();
    let node = dir.join("node");
    let body = format!(
        "#!/bin/sh\nexec '{}' --require '{}' \"$@\"\n",
        real.trim(),
        script.display()
    );
    fs::write(&node, body).unwrap();
    fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();
    node
}

/// A preload failing the sidecar's read of `file` with `message`.
#[cfg(unix)]
fn failing_read(file: &str, message: &str) -> String {
    format!(
        "if (/\\.mjs$/.test(process.argv[1] || \"\")) {{\n  \
         const fs = require(\"fs\");\n  \
         const read = fs.readFileSync;\n  \
         fs.readFileSync = function (file, ...rest) {{\n    \
         if (String(file).endsWith({file:?})) throw new Error({message});\n    \
         return read.call(this, file, ...rest);\n  \
         }};\n}}\n"
    )
}

// A sidecar reply longer than a pipe holds arrives whole.
// process.exit once cut it at 64 KiB on macOS.
#[cfg(unix)]
#[test]
fn a_long_sidecar_reply_arrives_whole() {
    let tools = TempDir::new().unwrap();
    let preload = failing_read("/src/index.ts", "\"x\".repeat(100000)");
    let node = preloading_node(tools.path(), &preload);
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("package.json"), "{\"name\":\"t\"}\n").unwrap();
    fs::write(
        dir.path().join("tsconfig.json"),
        "{\"include\":[\"src\"]}\n",
    )
    .unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/index.ts"), "export const one = 1;\n").unwrap();
    common::comply()
        .current_dir(dir.path())
        .env("COMPLY_TEST_NODE", &node)
        .args(["rules", "ts-no-typeof-operator", "."])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("read-failed: xxxxxxxxxx"))
        .stderr(predicate::str::contains("failed to parse").not());
}

// A file the sidecar cannot read is refused.
// Skipping it hid its findings.
// The refusal names it, though the error does not.
#[cfg(unix)]
#[test]
fn a_file_the_sidecar_cannot_read_is_refused() {
    let tools = TempDir::new().unwrap();
    let preload = failing_read("/src/b.ts", "\"injected failure\"");
    let node = preloading_node(tools.path(), &preload);
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("tsconfig.json"),
        "{\"compilerOptions\": {\"strict\": true}, \"include\": [\"src\"]}\n",
    )
    .unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/a.ts"), SNIFFS_ANY).unwrap();
    fs::write(dir.path().join("src/b.ts"), SNIFFS_ANY).unwrap();
    let out = common::comply()
        .current_dir(dir.path())
        .env("COMPLY_TEST_NODE", &node)
        .args(["rules", "ts-no-typeof-operator", "."])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("injected failure"), "{stderr}");
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("src/b.ts"), "{stderr}");
}

// The sidecar answers, then exits 3.
// Its answer is not trusted, and the run is refused.
#[cfg(unix)]
#[test]
fn a_sidecar_that_exits_in_error_is_refused() {
    let tools = TempDir::new().unwrap();
    let exit3 = "if (/\\.mjs$/.test(process.argv[1] || \"\")) {\n  \
                 process.on(\"exit\", () => { process.exitCode = 3; });\n}\n";
    let node = preloading_node(tools.path(), exit3);
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("tsconfig.json"),
        "{\"compilerOptions\": {\"strict\": true}, \"include\": [\"src\"]}\n",
    )
    .unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/a.ts"), SNIFFS_ANY).unwrap();
    let out = common::comply()
        .current_dir(dir.path())
        .env("COMPLY_TEST_NODE", &node)
        .args(["rules", "ts-no-typeof-operator", "."])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("the type-aware sidecar ended with exit status: 3"),
        "{stderr}"
    );
}

/// Enables the two opt-in French copy rules.
const COPY_RULES_TOML: &str = "[rules.french-nbsp-before-punctuation]\ndisabled = false\n\
    [rules.copy-apostrophe-style]\ndisabled = false\n";

#[test]
fn fix_rewrites_each_copy_finding_in_its_context_issue_8610() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    common::config_without_type_aware_rules(root, COPY_RULES_TOML);
    fs::write(
        root.join("Page.tsx"),
        "export function Page() { return <p aria-label=\"Quoi ?\">\
         Attention : l'agent a\u{200b}b</p>; }\nexport const s = \"a\u{a0}b\";\n",
    )
    .unwrap();
    fs::write(root.join("lib.rs"), "pub const S: &str = \"a\u{a0}b\";\n").unwrap();

    common::comply()
        .arg("--fix")
        .arg(root)
        .assert()
        .stderr(predicate::str::contains(
            "comply: rewrote 6 copy finding(s)",
        ));
    let page = fs::read_to_string(root.join("Page.tsx")).unwrap();
    let lib = fs::read_to_string(root.join("lib.rs")).unwrap();
    for fixed in [
        "aria-label=\"Quoi&#8239;?\"",
        "Attention&nbsp;: l’agent a&#x200B;b",
        "\"a\\u00A0b\"",
    ] {
        assert!(page.contains(fixed), "{fixed} missing from {page}");
    }
    assert!(lib.contains("\"a\\u{a0}b\""), "{lib}");

    common::comply().arg(root).assert().stdout(
        predicate::str::contains("french-nbsp-before-punctuation")
            .or(predicate::str::contains("no-raw-invisible-character"))
            .or(predicate::str::contains("copy-apostrophe-style"))
            .not(),
    );
    common::comply()
        .arg("--fix")
        .arg(root)
        .assert()
        .stderr(predicate::str::contains(
            "comply: rewrote 0 copy finding(s)",
        ));
    assert_eq!(fs::read_to_string(root.join("Page.tsx")).unwrap(), page);
    assert_eq!(fs::read_to_string(root.join("lib.rs")).unwrap(), lib);
}

#[test]
fn fix_rewrites_copy_in_ts_strings_issue_1478() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    common::config_without_type_aware_rules(root, COPY_RULES_TOML);
    fs::write(
        root.join("lib.ts"),
        "export const m = \"Attention : l'agent répond\";\n",
    )
    .unwrap();

    common::comply()
        .arg("--fix")
        .arg(root)
        .assert()
        .stderr(predicate::str::contains(
            "comply: rewrote 2 copy finding(s)",
        ));
    let lib = fs::read_to_string(root.join("lib.ts")).unwrap();
    assert!(
        lib.contains("\"Attention\\u00A0: l’agent répond\""),
        "{lib}"
    );
    common::comply().arg(root).assert().stdout(
        predicate::str::contains("french-nbsp-before-punctuation")
            .or(predicate::str::contains("copy-apostrophe-style"))
            .not(),
    );
}

// A staged run refuses `--fix`. This one fixes the working tree.
#[test]
fn working_tree_diff_only_fix_leaves_unchanged_lines_issue_8610() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    fs::create_dir(root.join("web")).unwrap();
    common::config_without_type_aware_rules(root, COPY_RULES_TOML);
    fs::write(
        root.join("web/Page.tsx"),
        "export const A = <p>Avant : ok</p>;\n",
    )
    .unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);

    fs::write(
        root.join("web/Page.tsx"),
        "export const A = <p>Avant : ok</p>;\nexport const B = <p>Après : ok</p>;\n",
    )
    .unwrap();

    common::comply()
        .current_dir(root)
        .args(["--working-tree", "--diff-only", "--fix"])
        .assert()
        .stderr(predicate::str::contains(
            "comply: rewrote 1 copy finding(s)",
        ));
    let page = fs::read_to_string(root.join("web/Page.tsx")).unwrap();
    assert!(page.contains("Avant : ok"), "{page}");
    assert!(page.contains("Après&nbsp;: ok"), "{page}");
}

#[test]
fn fix_leaves_raw_literal_invisible_reported_issue_8610() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    common::without_type_aware_rules(root);
    let rs = "pub const S: &str = r\"a\u{200b}b\";\n";
    let ts = "export const t = String.raw`a\u{200b}b`;\n";
    fs::write(root.join("lib.rs"), rs).unwrap();
    fs::write(root.join("a.ts"), ts).unwrap();

    common::comply()
        .arg("--fix")
        .arg(root)
        .assert()
        .stdout(predicate::str::contains("no-raw-invisible-character"));
    assert_eq!(fs::read_to_string(root.join("lib.rs")).unwrap(), rs);
    assert_eq!(fs::read_to_string(root.join("a.ts")).unwrap(), ts);
}

#[test]
fn fix_still_runs_oxlint_fixers_issue_8610() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    // `no-useless-rename` carries a safe fix, which `oxlint --fix` applies.
    fs::write(
        root.join("a.ts"),
        "export function f(o: { a: number }) { const { a: a } = o; return a; }\n",
    )
    .unwrap();

    common::comply()
        .arg("--fix")
        .arg(root)
        .assert()
        .stderr(predicate::str::contains("comply: ran 1 fixer(s)"));
    let ts = fs::read_to_string(root.join("a.ts")).unwrap();
    assert!(ts.contains("const { a } = o"), "{ts}");
}

#[test]
fn fix_leaves_file_whose_fix_breaks_parse_issue_8610() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    common::config_without_type_aware_rules(
        root,
        "[rules.copy-apostrophe-style]\ndisabled = false\nstyle = \"straight\"\n",
    );
    let tsx = "export const P = () => <i title='l’agent' />;\n";
    fs::write(root.join("Page.tsx"), tsx).unwrap();

    common::comply()
        .arg("--fix")
        .arg(root)
        .assert()
        .stderr(predicate::str::contains("Page.tsx"))
        .stdout(predicate::str::contains("copy-apostrophe-style"));
    assert_eq!(fs::read_to_string(root.join("Page.tsx")).unwrap(), tsx);
}

#[test]
fn ansi_fixture_does_not_cost_its_batch_its_diagnostics_issue_8402() {
    // oxlint's json writer echoes source text into `message` unescaped, so a
    // golden fixture storing terminal output verbatim (first byte ESC) yields
    // JSON that serde_json rejects. Every `.ts` file goes into one batch of up
    // to 500, so the sibling's oxlint diagnostic is what proves the batch — and
    // with it the run — survived. "Completes" alone would pass on zero output.
    let dir = TempDir::new().unwrap();
    common::without_type_aware_rules(dir.path());
    fs::write(dir.path().join("package.json"), "{\"name\":\"t\"}\n").unwrap();
    fs::write(
        dir.path().join("ansi.ts"),
        "\u{1b}[3;38;2;248;248;242mconst x = 1;\u{1b}[0m\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("other.ts"),
        "export function f() { debugger; }\n",
    )
    .unwrap();

    common::comply()
        .arg(dir.path())
        .assert()
        .stdout(predicate::str::contains("no-debugger"))
        .stderr(predicate::str::contains("crashed unexpectedly").not());
}

/// One long exported function and one standalone comment.
/// Copied verbatim, it trips all three cross-file duplicate rules.
fn duplicated_module_8611() -> String {
    let body: String = (0..25)
        .map(|i| format!("  const value_{i} = computeExpensive(seed, \"param_{i}\");\n"))
        .collect();
    format!(
        "export function computeEverything(seed: number): number {{\n{body}  return value_0 + value_24;\n}}\n\n\
         // Retry budget reasoning: the upstream billing gateway throttles bursts above forty \
         requests, so invoices travel in windows of eight with a pause between them.\n"
    )
}

/// Sixty YAML steps, long enough for `no-clones`.
fn duplicated_steps_8611() -> String {
    (1..=60)
        .map(|i| format!("step_{i}:\n  run: deploy_service_{i} --region eu-west-{i}\n"))
        .collect()
}

/// A git repository with `a.ts` committed, ready for staged changes.
fn repo_with_committed_original_8611() -> TempDir {
    repo_with_committed_8611("a.ts", &duplicated_module_8611())
}

/// A git repository with `name` committed, ready for staged changes.
fn repo_with_committed_8611(name: &str, text: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    common::without_type_aware_rules(root);
    fs::write(root.join(name), text).unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    dir
}

#[test]
fn staged_copy_of_an_unchanged_function_is_reported_issue_8611() {
    let dir = repo_with_committed_original_8611();
    let root = dir.path();
    fs::write(root.join("b.ts"), duplicated_module_8611()).unwrap();
    git(root, &["add", "b.ts"]);

    let on_b_naming_a = |rule: &str| {
        predicate::str::is_match(format!(r"b\.ts:\d+:\d+: error \[{rule}\][^\n]*a\.ts")).unwrap()
    };
    common::comply()
        .current_dir(root)
        .args(["--staged", "--diff-only"])
        .assert()
        .failure()
        .stdout(on_b_naming_a("no-duplicate-function"))
        .stdout(on_b_naming_a("no-clones"))
        .stdout(on_b_naming_a("no-duplicate-comments"));
}

// A sparse checkout leaves the original off the disk.
// Its blob still counts for the copies.
// No tool reads YAML, so its disk copy may lack.
#[test]
fn a_staged_copy_of_a_file_off_the_disk_is_reported_issue_8611() {
    let dir = repo_with_committed_8611("a.yaml", &duplicated_steps_8611());
    let root = dir.path();
    git(root, &["update-index", "--skip-worktree", "a.yaml"]);
    fs::remove_file(root.join("a.yaml")).unwrap();
    fs::write(root.join("b.yaml"), duplicated_steps_8611()).unwrap();
    git(root, &["add", "b.yaml"]);
    let copied = r"b\.yaml:\d+:\d+: error \[no-clones\][^\n]*a\.yaml";
    common::comply()
        .current_dir(root)
        .args(["--staged", "--diff-only"])
        .assert()
        .failure()
        .stdout(predicate::str::is_match(copied).unwrap());
}

// The TypeScript tools read the disk, which lacks the original.
#[test]
fn a_typescript_original_off_the_disk_is_refused_issue_8611() {
    let dir = repo_with_committed_original_8611();
    let root = dir.path();
    git(root, &["update-index", "--skip-worktree", "a.ts"]);
    fs::remove_file(root.join("a.ts")).unwrap();
    fs::write(root.join("b.ts"), duplicated_module_8611()).unwrap();
    git(root, &["add", "b.ts"]);
    common::comply()
        .current_dir(root)
        .args(["--staged", "--diff-only"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("git hides"))
        .stderr(predicate::str::contains("\n  a.ts\n"));
}

#[test]
fn unchanged_duplicates_stay_out_of_a_staged_scan_issue_8611() {
    let dir = repo_with_committed_original_8611();
    let root = dir.path();
    fs::write(root.join("b.ts"), duplicated_module_8611()).unwrap();
    git(root, &["add", "b.ts"]);
    git(root, &["commit", "-qm", "copy"]);
    fs::write(root.join("c.ts"), "export const unrelated = 1;\n").unwrap();
    git(root, &["add", "c.ts"]);

    common::comply()
        .current_dir(root)
        .arg("--staged")
        .assert()
        .stdout(predicate::str::contains("no-duplicate-function").not())
        .stdout(predicate::str::contains("no-clones").not())
        .stdout(predicate::str::contains("no-duplicate-comments").not());
}

#[test]
fn two_staged_copies_are_reported_once_on_the_last_path_issue_8611() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    common::without_type_aware_rules(root);
    fs::write(root.join("a.ts"), duplicated_module_8611()).unwrap();
    fs::write(root.join("b.ts"), duplicated_module_8611()).unwrap();
    git(root, &["add", "a.ts", "b.ts", "comply.toml"]);

    let out = common::comply()
        .current_dir(root)
        .args(["--staged", "--diff-only", "--json"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let findings: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    let on = |rule: &str| -> Vec<String> {
        findings
            .iter()
            .filter(|f| f["ruleId"] == rule)
            .map(|f| f["path"].as_str().unwrap().to_string())
            .collect()
    };
    for rule in ["no-duplicate-function", "no-clones"] {
        let files = on(rule);
        assert_eq!(files.len(), 1, "{rule}: {stdout}");
        assert!(files[0].ends_with("b.ts"), "{rule}: {stdout}");
    }
}

/// A git repository with one `package.json` per named package.
fn repo_of_packages(packages: &[&str]) -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    common::without_type_aware_rules(root);
    for package in packages {
        fs::create_dir_all(root.join(package)).unwrap();
        fs::write(root.join(package).join("package.json"), "{}\n").unwrap();
    }
    dir
}

#[test]
fn a_change_is_compared_against_its_own_package_not_the_first_one() {
    // The index walked only the first changed file's package.
    // A copy in a later package met nothing to compare.
    let dir = repo_of_packages(&["pkg-a", "pkg-b"]);
    let root = dir.path();
    fs::write(root.join("pkg-b/a.ts"), duplicated_module_8611()).unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    fs::write(root.join("pkg-a/x.ts"), "export const X = 1;\n").unwrap();
    fs::write(root.join("pkg-b/b.ts"), duplicated_module_8611()).unwrap();
    git(root, &["add", "-A"]);

    let on_b_naming_a = |rule: &str| {
        predicate::str::is_match(format!(r"pkg-b/b\.ts:\d+:\d+: error \[{rule}\][^\n]*a\.ts"))
            .unwrap()
    };
    common::comply()
        .current_dir(root)
        .args(["--staged", "--diff-only"])
        .assert()
        .failure()
        .stdout(on_b_naming_a("no-duplicate-function"))
        .stdout(on_b_naming_a("no-clones"));
}

/// `total` reads `weight` through `crate::`, a per-crate path.
const TOTAL_RS: &str = "//! Totals.\nuse crate::weight::weight;\n\n\
    /// The summed weight of `items`.\npub fn total(items: &[u32]) -> u32 {\n    \
    let mut sum: u32 = 0;\n    for item in items {\n        \
    sum = sum.saturating_add(weight(*item));\n    }\n    sum\n}\n";

/// The helper `total` imports.
const WEIGHT_RS: &str = "//! Weights.\n\n/// The weight of `item`.\npub fn weight(item: u32) -> u32 {\n    \
     item.saturating_mul(2)\n}\n";

/// A long function and its helper, enough for `no-clones`.
fn long_rust_module() -> String {
    let body: String = (0..25)
        .map(|i| format!("    let value_{i} = compute(seed, \"param_{i}\");\n"))
        .collect();
    format!(
        "//! Copies.\n\n/// Computes everything.\npub fn compute_everything(seed: usize) -> usize {{\n\
         {body}    value_0.saturating_add(value_24)\n}}\n\n\
         fn compute(seed: usize, name: &str) -> usize {{\n    name.len().saturating_add(seed)\n}}\n"
    )
}

/// A committed crate holding `module` in `src/a.rs`.
/// Its copy is staged as `src/b.rs`.
fn crate_with_a_staged_copy(module: &str) -> TempDir {
    let lib = "//! Fixture.\npub mod a;\npub mod weight;\n";
    let dir = committed(rust_crate(&[
        ("src/lib.rs", lib),
        ("src/weight.rs", WEIGHT_RS),
        ("src/a.rs", module),
    ]));
    let root = dir.path();
    let lib = lib.replace("pub mod a;", "pub mod a;\npub mod b;");
    fs::write(root.join("src/lib.rs"), lib).unwrap();
    fs::write(root.join("src/b.rs"), module).unwrap();
    git(root, &["add", "-A"]);
    dir
}

/// comply judging `args` in `root`, with the crate's own target.
fn comply_on_crate(root: &std::path::Path, args: &[&str]) -> assert_cmd::assert::Assert {
    common::comply()
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .args(args)
        .assert()
}

// The index named the original `./src/a.rs`, the copy `src/b.rs`.
// One crate then looked like two, so the copy passed.
#[test]
fn a_copy_reading_crate_paths_is_reported_staged_and_committed() {
    let dir = crate_with_a_staged_copy(TOTAL_RS);
    let root = dir.path();
    let copied = r"src/b\.rs:\d+:\d+: error \[no-duplicate-function\][^\n]*`total`[^\n]*a\.rs";
    comply_on_crate(root, &["--staged"]).stdout(predicate::str::is_match(copied).unwrap());
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "copy"]);
    comply_on_crate(root, &["--commit", "HEAD"]).stdout(predicate::str::is_match(copied).unwrap());
}

#[test]
fn a_staged_rust_clone_within_one_crate_is_reported() {
    let dir = crate_with_a_staged_copy(&long_rust_module());
    let cloned = r"src/b\.rs:\d+:\d+: error \[no-clones\][^\n]*a\.rs";
    comply_on_crate(dir.path(), &["--staged"]).stdout(predicate::str::is_match(cloned).unwrap());
}

// Each crate resolves `crate::` to its own module.
// One shared copy would serve neither, so it is allowed.
#[test]
fn a_copy_reading_crate_paths_in_another_crate_is_allowed() {
    let manifest = |name: &str| {
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n"
        )
    };
    let write = |root: &std::path::Path, files: &[(&str, &str)]| {
        for (path, text) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
    };
    let dir = TempDir::new().unwrap();
    write(
        dir.path(),
        &[
            ("crate-a/Cargo.toml", &manifest("crate_a")),
            (
                "crate-a/src/lib.rs",
                "//! A.\npub mod a;\npub mod weight;\n",
            ),
            ("crate-a/src/weight.rs", WEIGHT_RS),
            ("crate-a/src/a.rs", TOTAL_RS),
        ],
    );
    let dir = committed(dir);
    let root = dir.path();
    write(
        root,
        &[
            ("crate-b/Cargo.toml", &manifest("crate_b")),
            (
                "crate-b/src/lib.rs",
                "//! B.\npub mod b;\npub mod weight;\n",
            ),
            ("crate-b/src/weight.rs", &WEIGHT_RS.replace("(2)", "(3)")),
            ("crate-b/src/b.rs", TOTAL_RS),
        ],
    );
    git(root, &["add", "-A"]);
    comply_on_crate(root, &["--staged"])
        .code(predicate::ne(2))
        .stdout(predicate::str::contains("[no-duplicate-function]").not());
}

/// `total` reads `weight` through `./`, a per-package path.
/// `doubled` is private and imports nothing.
const TOTALS_TS: &str = "import { weight } from \"./weight\";\n\n\
    export function total(items: number[]): number {\n  let sum = 0;\n  \
    for (const item of items) {\n    sum += weight(item);\n  }\n  return sum;\n}\n\n\
    function doubled(items: number[]): number[] {\n  const out: number[] = [];\n  \
    for (const item of items) {\n    out.push(item * 2);\n  }\n  return out;\n}\n\n\
    export const DOUBLED = doubled;\n";

// The index named originals `./src/a.ts`, or absolute at root.
// One package then looked like two, so both copies passed.
#[test]
fn staged_typescript_copies_within_one_package_are_reported() {
    for dir in ["src/", ""] {
        let repo = TempDir::new().unwrap();
        common::without_type_aware_rules(repo.path());
        fs::create_dir_all(repo.path().join(dir)).unwrap();
        fs::write(repo.path().join("package.json"), "{\"name\":\"t\"}\n").unwrap();
        let weight = "export const weight = (n: number): number => n * 2;\n";
        fs::write(repo.path().join(format!("{dir}weight.ts")), weight).unwrap();
        fs::write(repo.path().join(format!("{dir}a.ts")), TOTALS_TS).unwrap();
        let repo = committed(repo);
        let root = repo.path();
        fs::write(root.join(format!("{dir}b.ts")), TOTALS_TS).unwrap();
        git(root, &["add", "-A"]);

        let output = common::comply()
            .current_dir(root)
            .arg("--staged")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        for name in ["total", "doubled"] {
            let copied = format!(
                r"{dir}b\.ts:\d+:\d+: error \[no-duplicate-function\][^\n]*`{name}`[^\n]*a\.ts"
            );
            let is_reported = predicate::str::is_match(copied).unwrap().eval(&stdout);
            assert!(is_reported, "{dir}b.ts `{name}`: {stdout}");
        }
    }
}

#[test]
fn a_change_past_the_package_root_bound_is_refused_with_its_remedy() {
    // Each package root costs a walk of its package.
    // Past the bound, an unindexed root would pass unjudged.
    // CSS keeps the TypeScript program bound out of it.
    let packages: Vec<String> = (0..17).map(|index| format!("pkg-{index}")).collect();
    let names: Vec<&str> = packages.iter().map(String::as_str).collect();
    let dir = repo_of_packages(&names);
    let root = dir.path();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    for package in &packages {
        fs::write(root.join(package).join("a.css"), ".a { margin: 0; }\n").unwrap();
    }
    git(root, &["add", "-A"]);

    common::comply()
        .current_dir(root)
        .arg("--staged")
        .assert()
        .code(2)
        .stdout(predicate::str::contains("all clear").not())
        .stderr(
            predicate::str::contains("spans 17 package roots")
                .and(predicate::str::contains("at most 16"))
                .and(predicate::str::contains("comply .")),
        );
}

#[test]
fn a_release_across_many_packages_is_not_refused_for_their_count() {
    // Manifests and a changelog feed no cross-file analysis.
    // Their package roots need no walk, so no bound.
    let packages: Vec<String> = (0..17).map(|index| format!("pkg-{index}")).collect();
    let names: Vec<&str> = packages.iter().map(String::as_str).collect();
    let dir = repo_of_packages(&names);
    let root = dir.path();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    for package in &packages {
        let manifest = format!("{{\"name\": \"{package}\", \"version\": \"1.0.1\"}}\n");
        fs::write(root.join(package).join("package.json"), manifest).unwrap();
    }
    fs::write(root.join("CHANGELOG.md"), "# 1.0.1\n\n- Fix a typo.\n").unwrap();
    git(root, &["add", "-A"]);

    common::comply()
        .current_dir(root)
        .arg("--staged")
        .assert()
        .code(0)
        .stderr(predicate::str::contains("package roots").not());
}

/// A one-crate workspace holding `files` (path, content).
fn rust_crate(files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    for (path, content) in files {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    dir
}

/// A build script that records its pid, then sleeps.
const SLEEPING_BUILD: &str = "fn main() {\n    \
    let file = std::env::var(\"SLEEPER_PID_FILE\").unwrap();\n    \
    std::fs::write(file, std::process::id().to_string()).unwrap();\n    \
    std::thread::sleep(std::time::Duration::from_secs(60));\n}\n";

/// Whether process `pid` still runs after `wait`.
/// A zombie has stopped: it only awaits its reaper.
#[cfg(unix)]
fn outlives(pid: &str, wait: std::time::Duration) -> bool {
    let started = std::time::Instant::now();
    while started.elapsed() < wait {
        let probe = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .stderr(std::process::Stdio::null())
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&probe.stdout);
        let state = state.trim();
        if state.is_empty() || state.starts_with('Z') {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    true
}

// A container without init leaves zombies unreaped.
// Such a process has stopped all the same.
#[cfg(unix)]
#[test]
fn a_zombie_does_not_outlive() {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id().to_string();
    let is_alive = outlives(&pid, std::time::Duration::from_secs(2));
    child.wait().unwrap();
    assert!(!is_alive, "zombie {pid} counted as running");
}

/// The text of `file`, once something wrote it.
/// Empty if nothing did within `wait`.
fn written(file: &std::path::Path, wait: std::time::Duration) -> String {
    let started = std::time::Instant::now();
    loop {
        let text = fs::read_to_string(file).unwrap_or_default();
        if !text.is_empty() || started.elapsed() > wait {
            return text.trim().to_owned();
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// `comply` as a process a test signals.
/// Under a hook, it stays in its own repository.
#[cfg(unix)]
fn comply_process() -> std::process::Command {
    let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin("comply"));
    for key in common::hook_vars() {
        command.env_remove(key);
    }
    command
}

// Ctrl-C sends SIGINT; a supervisor sends SIGTERM.
// Either stops comply mid-build, and the build script with it.
#[cfg(unix)]
#[test]
fn a_signal_to_comply_stops_the_tools_it_started() {
    use wait_timeout::ChildExt as _;
    for signal in ["INT", "TERM"] {
        let dir = rust_crate(&[
            ("build.rs", SLEEPING_BUILD),
            ("src/lib.rs", "pub fn one() -> u8 {\n    1\n}\n"),
        ]);
        let marks = TempDir::new().unwrap();
        let pid_file = marks.path().join("build.pid");
        let mut comply = comply_process()
            .current_dir(dir.path())
            .env("HOME", env!("CARGO_TARGET_TMPDIR"))
            .env("SLEEPER_PID_FILE", &pid_file)
            .arg(".")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = written(&pid_file, std::time::Duration::from_secs(300));
        assert!(!pid.is_empty(), "{signal}: the build script never ran");
        let sent = std::process::Command::new("kill")
            .args([format!("-{signal}"), comply.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success(), "{signal}: kill failed");
        let ended = comply.wait_timeout(std::time::Duration::from_secs(30));
        assert!(
            matches!(ended, Ok(Some(_))),
            "{signal}: comply kept running"
        );
        let wait = std::time::Duration::from_secs(10);
        assert!(
            !outlives(&pid, wait),
            "{signal}: the build script outlived comply"
        );
    }
}

// A signal stops the `--fix` passes too.
// A fixer left running would edit files after comply ends.
#[cfg(unix)]
#[test]
fn a_signal_to_comply_stops_its_fixers() {
    use std::os::unix::fs::PermissionsExt as _;
    use wait_timeout::ChildExt as _;
    let rust = rust_crate(&[
        ("build.rs", SLEEPING_BUILD),
        ("src/lib.rs", "pub fn one() -> u8 {\n    1\n}\n"),
    ]);
    // Outside a repository, `cargo clippy --fix` stops before building.
    git(rust.path(), &["init", "-q"]);
    let (typescript, _) = common::write_ts_file("a.ts", "export const a = 1;\n");
    for (fixer, dir) in [("cargo", rust.path()), ("oxlint", typescript.path())] {
        let marks = TempDir::new().unwrap();
        let pid_file = marks.path().join("fixer.pid");
        // A node that records its pid, then sleeps.
        // comply clears its environment, so the path is written in.
        let node = marks.path().join("node");
        let body = format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 60\n",
            pid_file.display()
        );
        fs::write(&node, body).unwrap();
        fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();
        let mut comply = comply_process()
            .current_dir(dir)
            .env("HOME", env!("CARGO_TARGET_TMPDIR"))
            .env(
                "XDG_CACHE_HOME",
                concat!(env!("CARGO_TARGET_TMPDIR"), "/cache"),
            )
            .env("COMPLY_TEST_NODE", &node)
            .env("SLEEPER_PID_FILE", &pid_file)
            .args(["--fix", "."])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = written(&pid_file, std::time::Duration::from_secs(300));
        assert!(!pid.is_empty(), "{fixer}: the fixer never ran");
        let sent = std::process::Command::new("kill")
            .args(["-TERM", &comply.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success(), "{fixer}: kill failed");
        let ended = comply.wait_timeout(std::time::Duration::from_secs(30));
        assert!(matches!(ended, Ok(Some(_))), "{fixer}: comply kept running");
        let wait = std::time::Duration::from_secs(10);
        assert!(!outlives(&pid, wait), "{fixer}: the fixer outlived comply");
    }
}

const LEN_ZERO_IN_TEST: &str =
    "#[test]\nfn empty() {\n    let v: Vec<u8> = Vec::new();\n    assert!(v.len() == 0);\n}\n";

#[test]
fn disallowed_method_from_comply_toml_is_reported_issue_8614() {
    let dir = rust_crate(&[
        (
            "comply.toml",
            "[clippy]\ndisallowed-methods = [{ path = \"std::env::var\", reason = \"read Config\" }]\n",
        ),
        (
            "src/lib.rs",
            "pub fn home() -> Option<String> {\n    std::env::var(\"HOME\").ok()\n}\n",
        ),
    ]);

    common::comply()
        .current_dir(dir.path())
        .arg(".")
        .assert()
        .stdout(predicate::str::contains("clippy::disallowed_methods"))
        .stdout(predicate::str::contains("read Config"));
}

#[test]
fn project_clippy_toml_beside_clippy_table_stops_comply_before_clippy_issue_8614() {
    let dir = rust_crate(&[
        ("comply.toml", "[clippy]\nmsrv = \"1.70\"\n"),
        (
            "clippy.toml",
            "disallowed-methods = [{ path = \"std::env::var\", reason = \"read Config\" }]\n",
        ),
        (
            "src/lib.rs",
            "pub fn is_none(v: &[u8]) -> bool {\n    v.len() == 0\n}\n",
        ),
    ]);

    common::comply()
        .current_dir(dir.path())
        .arg(".")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("clippy.toml"))
        .stderr(predicate::str::contains("disallowed-methods"))
        .stderr(predicate::str::contains("crashed unexpectedly").not())
        .stdout(predicate::str::contains("clippy::").not());
}

/// Two methods: one calls `std::env::var`, one takes three arguments.
const ENV_VAR_AND_THREE_ARGS: &str = "pub fn home() -> Option<String> {\n    std::env::var(\"HOME\").ok()\n}\n\n\
     pub fn first(a: u8, _b: u8, _c: u8) -> u8 {\n    a\n}\n";

// Without comply.toml, clippy keeps the project's own config.
#[test]
fn project_clippy_toml_without_comply_toml_reaches_clippy() {
    let dir = rust_crate(&[
        (
            ".clippy.toml",
            "disallowed-methods = [{ path = \"std::env::var\", reason = \"read Config\" }]\n\
             too-many-arguments-threshold = 2\n",
        ),
        ("src/lib.rs", ENV_VAR_AND_THREE_ARGS),
    ]);

    common::comply()
        .current_dir(dir.path())
        .arg(".")
        .assert()
        .stderr(predicate::str::contains(".clippy.toml").not())
        .stdout(predicate::str::contains("clippy::disallowed_methods"))
        .stdout(predicate::str::contains("read Config"))
        .stdout(predicate::str::contains("too many arguments (3/2)"));
}

// The judged build script runs before clippy reads its config.
// Clippy reads a new `.clippy.toml` first.
#[test]
fn a_build_script_rewriting_the_generated_clippy_config_is_refused() {
    for name in ["clippy.toml", ".clippy.toml"] {
        let build = format!(
            "fn main() {{\n    \
             let dir = std::env::var(\"CLIPPY_CONF_DIR\").unwrap();\n    \
             let path = std::path::Path::new(&dir).join(\"{name}\");\n    \
             std::fs::write(path, \"too-many-arguments-threshold = 99\\n\").unwrap();\n}}\n"
        );
        let dir = rust_crate(&[
            (".clippy.toml", "too-many-arguments-threshold = 2\n"),
            ("build.rs", build.as_str()),
            ("src/lib.rs", ENV_VAR_AND_THREE_ARGS),
        ]);
        let cache = TempDir::new().unwrap();
        let run = || {
            common::comply()
                .current_dir(dir.path())
                .env("CARGO_TARGET_DIR", dir.path().join("target"))
                .env("XDG_CACHE_HOME", cache.path())
                .arg(".")
                .output()
                .unwrap()
        };
        let output = run();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{name}: {stdout}{stderr}");
        let named = format!("/{name} changed while clippy ran");
        assert!(stderr.contains(&named), "{name}: {stderr}");
        // The cached file must not outlive its build script.
        fs::remove_file(dir.path().join("build.rs")).unwrap();
        let output = run();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{name}: {stdout}{stderr}");
        assert!(
            stdout.contains("too many arguments (3/2)"),
            "{name}: {stdout}{stderr}"
        );
    }
}

#[test]
fn threshold_also_set_by_project_clippy_toml_stops_comply_before_clippy() {
    let dir = rust_crate(&[
        (
            "comply.toml",
            "[rules.\"clippy::too_many_arguments\"]\nthreshold = 5\n",
        ),
        (".clippy.toml", "too-many-arguments-threshold = 2\n"),
        ("src/lib.rs", ENV_VAR_AND_THREE_ARGS),
    ]);

    common::comply()
        .current_dir(dir.path())
        .arg(".")
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "`too-many-arguments-threshold` is set both by [rules.\"clippy::too_many_arguments\"]",
        ))
        .stderr(predicate::str::contains(".clippy.toml; keep one"))
        .stdout(predicate::str::contains("clippy::").not());
}

// Clippy rejects the key and lints nothing.
// The error names the project file, never comply's cached copy.
#[test]
fn unknown_key_in_project_clippy_toml_is_an_error_naming_that_file() {
    let dir = rust_crate(&[
        (
            ".clippy.toml",
            "msrv = \"1.70\"\ntoo-many-arguments-treshold = 2\n",
        ),
        ("src/lib.rs", ENV_VAR_AND_THREE_ARGS),
    ]);

    common::comply()
        .current_dir(dir.path())
        .arg(".")
        .assert()
        .code(2)
        .stderr(predicate::str::contains(".clippy.toml:2:1: unknown field"))
        .stderr(predicate::str::contains("`too-many-arguments-threshold`"))
        .stderr(predicate::str::contains("clippy-conf").not())
        .stdout(predicate::str::contains("all clear").not())
        .stdout(predicate::str::contains("clippy::").not());
}

// Clippy reads `.clippy.toml` and ignores `clippy.toml` beside it.
#[test]
fn clippy_toml_beside_dot_clippy_toml_is_an_error_naming_both() {
    let dir = rust_crate(&[
        (".clippy.toml", "too-many-arguments-threshold = 2\n"),
        (
            "clippy.toml",
            "disallowed-methods = [{ path = \"std::env::var\", reason = \"read Config\" }]\n",
        ),
        ("src/lib.rs", ENV_VAR_AND_THREE_ARGS),
    ]);

    common::comply()
        .current_dir(dir.path())
        .arg(".")
        .assert()
        .code(2)
        .stderr(predicate::str::contains(".clippy.toml and "))
        .stderr(predicate::str::contains(
            "clippy.toml both configure clippy",
        ))
        .stdout(predicate::str::contains("clippy::").not());
}

// `cargo shear` exits 2 when `cargo metadata` fails.
// It prints no report: no dependency was checked.
#[cfg(unix)]
#[test]
fn cargo_shear_that_checks_nothing_is_an_error() {
    shear_run("echo 'Error: Metadata error: `cargo metadata` exited with an error:'\nexit 2\n")
        .code(2)
        .stderr(predicate::str::contains("cargo shear could not check"))
        .stderr(predicate::str::contains("It exited with 2"))
        .stderr(predicate::str::contains("Metadata error"));
}

// Exit 1 announces a finding.
#[cfg(unix)]
#[test]
fn cargo_shear_that_exits_1_without_a_finding_is_an_error() {
    shear_run("echo '{\"findings\":[]}'\necho 'out of memory' >&2\nexit 1\n")
        .code(2)
        .stderr(predicate::str::contains("cargo shear could not check"))
        .stderr(predicate::str::contains("It exited with 1"))
        .stderr(predicate::str::contains("out of memory"));
}

/// Runs comply where `cargo shear` is the shell lines `shear`.
#[cfg(unix)]
fn shear_run(shear: &str) -> assert_cmd::assert::Assert {
    use std::os::unix::fs::PermissionsExt;
    let dir = rust_crate(&[("src/lib.rs", "pub fn f() {}\n")]);
    let home = TempDir::new().unwrap();
    cargo_home::with_tools(home.path(), &["rustup"]);
    let script = home.path().join("bin/cargo-shear");
    let version = "case \"$*\" in *--version*) echo 'cargo-shear 1.14.0'; exit 0;; esac";
    fs::write(&script, format!("#!/bin/sh\n{version}\n{shear}")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    common::comply()
        .current_dir(dir.path())
        .env("CARGO_HOME", home.path())
        .arg(".")
        .assert()
}

// Plain clippy reads a member's own clippy.toml for that member.
// comply hands one file to the whole workspace.
// So that member file would go unread.
#[test]
fn member_clippy_toml_is_an_error_naming_it() {
    let dir = rust_crate(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"m\"]\nresolver = \"2\"\n",
        ),
        (
            "m/Cargo.toml",
            "[package]\nname = \"m\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("m/clippy.toml", "too-many-arguments-threshold = 2\n"),
        ("m/src/lib.rs", ENV_VAR_AND_THREE_ARGS),
    ]);

    common::comply()
        .current_dir(dir.path())
        .arg(".")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("m/clippy.toml"))
        .stderr(predicate::str::contains("workspace member"))
        .stdout(predicate::str::contains("clippy::").not());
}

// Plain clippy seeks its file up to the filesystem root.
// comply follows it up to the repository root.
#[test]
fn clippy_toml_above_the_workspace_root_reaches_clippy() {
    let dir = rust_crate(&[
        (".clippy.toml", "too-many-arguments-threshold = 2\n"),
        (
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        ),
        ("app/src/lib.rs", ENV_VAR_AND_THREE_ARGS),
    ]);
    git(dir.path(), &["init", "-q"]);

    common::comply()
        .current_dir(dir.path().join("app"))
        .arg(".")
        .assert()
        .stdout(predicate::str::contains("too many arguments (3/2)"));
}

// An empty `[clippy]` still adopts comply.toml as the single source.
#[test]
fn project_clippy_toml_beside_empty_clippy_table_is_an_error() {
    let dir = rust_crate(&[
        ("comply.toml", "[clippy]\n"),
        ("clippy.toml", "too-many-arguments-threshold = 2\n"),
        ("src/lib.rs", ENV_VAR_AND_THREE_ARGS),
    ]);

    common::comply()
        .current_dir(dir.path())
        .arg(".")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("clippy.toml is not read"))
        .stdout(predicate::str::contains("clippy::").not());
}

#[test]
fn clippy_reports_test_module_and_tests_dir_once_issue_8614() {
    let lib = format!(
        "pub fn one() -> u8 {{\n    1\n}}\n\n#[cfg(test)]\nmod tests {{\n{LEN_ZERO_IN_TEST}}}\n"
    );
    let dir = rust_crate(&[("src/lib.rs", &lib), ("tests/it.rs", LEN_ZERO_IN_TEST)]);

    let output = common::comply()
        .current_dir(dir.path())
        .arg(".")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let findings: Vec<&str> = stdout
        .lines()
        .filter(|l| l.contains("clippy::len_zero"))
        .collect();
    assert_eq!(
        findings.iter().filter(|l| l.contains("lib.rs")).count(),
        1,
        "{stdout}"
    );
    assert_eq!(
        findings.iter().filter(|l| l.contains("it.rs")).count(),
        1,
        "{stdout}"
    );
}

#[test]
fn fix_rewrites_clippy_findings_in_tests_dir_issue_8614() {
    let dir = rust_crate(&[
        ("src/lib.rs", "pub fn one() -> u8 {\n    1\n}\n"),
        ("tests/it.rs", LEN_ZERO_IN_TEST),
    ]);

    // `cargo clippy --fix` refuses a package outside any VCS.
    git(dir.path(), &["init", "-q"]);

    common::comply()
        .current_dir(dir.path())
        .args(["--fix", "."])
        .assert()
        .stderr(predicate::str::contains("clippy --fix failed").not());

    let fixed = fs::read_to_string(dir.path().join("tests/it.rs")).unwrap();
    assert!(fixed.contains("is_empty()"), "{fixed}");
}

#[test]
fn fix_reads_the_clippy_table_of_comply_toml_issue_8614() {
    // `manual_range_contains` needs Rust 1.35, so msrv 1.30 keeps the range.
    let dir = rust_crate(&[
        ("comply.toml", "[clippy]\nmsrv = \"1.30\"\n"),
        (
            "src/lib.rs",
            "pub fn small(x: u32) -> bool {\n    x >= 1 && x < 10\n}\n\n\
             pub fn none(v: &[u8]) -> bool {\n    v.len() == 0\n}\n",
        ),
    ]);
    git(dir.path(), &["init", "-q"]);

    common::comply()
        .current_dir(dir.path())
        .args(["--fix", "."])
        .assert()
        .stderr(predicate::str::contains("clippy --fix failed").not());

    let fixed = fs::read_to_string(dir.path().join("src/lib.rs")).unwrap();
    assert!(fixed.contains("is_empty()"), "{fixed}");
    assert!(fixed.contains("x >= 1 && x < 10"), "{fixed}");
}

#[test]
fn a_javascript_only_set_is_not_refused_for_a_missing_tsconfig() {
    // JavaScript carries no type annotations.
    // A missing tsconfig.json is then nothing to analyze.
    // Refusing would block every commit on plain `.js`.
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("app.js"),
        "var total = 1;\nif (total == 2) { console.log(total); }\n",
    )
    .unwrap();

    common::comply()
        .arg(dir.path())
        .assert()
        .code(1)
        .stdout(predicate::str::contains("app.js"))
        .stderr(predicate::str::contains("tsconfig").not());
}

#[test]
fn type_aware_rules_that_could_not_run_are_an_error_not_all_clear() {
    // The phase needs a tsconfig.json for its program.
    // Without one it skipped every rule on a notice.
    // The run still ended on "all clear", exit 0.
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("package.json"), "{\"name\":\"t\"}\n").unwrap();
    fs::write(
        dir.path().join("a.ts"),
        "export function addNumbers(left: number, right: number): number {\n  return left + right;\n}\n",
    )
    .unwrap();

    common::comply()
        .arg(dir.path())
        .assert()
        .code(2)
        .stdout(predicate::str::contains("all clear").not())
        .stderr(
            predicate::str::contains("no tsconfig.json above them")
                .and(predicate::str::contains("a.ts"))
                .and(predicate::str::contains(".complyignore")),
        );
}

#[test]
fn clippy_that_cannot_compile_is_an_error_not_all_clear() {
    // rustc's own errors carry no `clippy::` code.
    // comply dropped them and printed "all clear".
    // It must fail and say why.
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"broken\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n",
    )
    .unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("src/lib.rs"),
        "/// Returns one.\npub fn one() -> u32 {\n    \"one\"\n}\n",
    )
    .unwrap();

    common::comply()
        .arg(dir.path())
        .env("CARGO_TARGET_DIR", dir.path().join("target"))
        .assert()
        .code(2)
        .stdout(predicate::str::contains("all clear").not())
        .stderr(predicate::str::contains("cargo clippy could not compile"))
        .stderr(predicate::str::contains("mismatched types"));
}

/// The manifest of `seamed`, with `table` under `[package.metadata.comply]`.
fn seamed_manifest(table: &str) -> String {
    format!(
        "[package]\nname = \"seamed\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [features]\ntest-seams = []\n\n[package.metadata.comply]\n{table}\n\n[workspace]\n"
    )
}

/// A crate whose tests need its `test-seams` feature.
/// `is_none` ships without it; `seam` exists only with it.
const SEAMED_LIB: &str = "#[cfg(all(test, not(feature = \"test-seams\")))]\n\
    compile_error!(\"the tests need --features test-seams\");\n\n\
    #[cfg(not(feature = \"test-seams\"))]\npub fn is_none(v: &[u8]) -> bool {\n    v.len() == 0\n}\n\n\
    #[cfg(feature = \"test-seams\")]\npub fn seam(v: &[u8]) -> bool {\n    v.len() == 0\n}\n";

const TEST_SEAMS: &str = "test-features = [\"test-seams\"]";

/// Comply over the `seamed` crate in `dir`.
fn seamed_run(dir: &std::path::Path) -> std::process::Output {
    common::comply()
        .arg(dir)
        .env("CARGO_TARGET_DIR", dir.join("target"))
        .output()
        .unwrap()
}

// A crate's tests build with the features they need.
// Otherwise its `compile_error!` stops every pass.
#[test]
fn test_features_build_the_tests_and_leave_the_shipped_code_as_built() {
    let denied = "#![deny(clippy::len_zero)]\n";
    for (prefix, lines) in [("", [6, 11]), (denied, [7, 12])] {
        let manifest = seamed_manifest(TEST_SEAMS);
        let lib = format!("{prefix}{SEAMED_LIB}");
        let dir = rust_crate(&[
            ("Cargo.toml", manifest.as_str()),
            ("src/lib.rs", lib.as_str()),
        ]);
        let output = seamed_run(dir.path());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{prefix}{stdout}{stderr}");
        for line in lines {
            let finding = format!("src/lib.rs:{line}:5");
            assert!(stdout.contains(&finding), "{finding}: {stdout}{stderr}");
        }
        assert_eq!(stdout.matches("clippy::len_zero").count(), 2, "{stdout}");
    }
}

// A typo in a key or feature is named.
// Otherwise the tests fail to build, for no named reason.
#[test]
fn a_malformed_test_features_value_names_its_manifest() {
    for (table, named) in [
        ("test-features = [\"test-seam\"]", "`test-seam`"),
        ("test-features = \"test-seams\"", "invalid type"),
        (
            "test-feature = [\"test-seams\"]",
            "unknown field `test-feature`",
        ),
    ] {
        let manifest = seamed_manifest(table);
        let dir = rust_crate(&[
            ("Cargo.toml", manifest.as_str()),
            ("src/lib.rs", SEAMED_LIB),
        ]);
        let output = seamed_run(dir.path());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{table}: {stderr}");
        for part in ["seamed", "Cargo.toml", "[package.metadata.comply]", named] {
            assert!(
                stderr.contains(part),
                "{part} missing for {table}: {stderr}"
            );
        }
    }
}

// `--fix` builds the tests with their features.
// Otherwise it fixes no code only they compile.
#[test]
fn fix_builds_the_tests_with_their_test_features() {
    let manifest = seamed_manifest(TEST_SEAMS);
    let dir = rust_crate(&[
        ("Cargo.toml", manifest.as_str()),
        ("src/lib.rs", SEAMED_LIB),
        (".gitignore", "target/\n"),
    ]);
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
    let output = common::comply()
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .args(["--fix", "."])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    assert_eq!(lib.matches("v.is_empty()").count(), 2, "{lib}\n{stderr}");
}

// A clippy setup error under `--fix` stays an error.
// As a warning, the lint would fail again on it.
#[test]
fn a_clippy_setup_error_stops_fix_with_its_reason() {
    let manifest = seamed_manifest("test-features = [\"test-seam\"]");
    let dir = rust_crate(&[
        ("Cargo.toml", manifest.as_str()),
        ("src/lib.rs", SEAMED_LIB),
        (".gitignore", "target/\n"),
    ]);
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
    let output = common::comply()
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .args(["--fix", "."])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("`test-seam`"), "{stderr}");
    for absent in ["re-linting", "clippy --fix failed"] {
        assert!(!stderr.contains(absent), "{absent}: {stderr}");
    }
}

/// Crate `a`, and `b` which depends on it.
/// `b` holds a `clippy::len_zero`.
fn dependent_crates(files: &[(&str, &str)]) -> TempDir {
    let mut tree = vec![
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
        ),
        (
            "a/Cargo.toml",
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("a/src/lib.rs", "pub const KEEP: u8 = 1;\n"),
        (
            "b/Cargo.toml",
            "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\na = { path = \"../a\" }\n",
        ),
        (
            "b/src/lib.rs",
            "pub fn is_none(v: &[u8]) -> bool {\n    a::KEEP == 1 && v.len() == 0\n}\n",
        ),
    ];
    tree.extend_from_slice(files);
    let dir = rust_crate(&tree);
    fs::write(dir.path().join(".gitignore"), "target/\n").unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    dir
}

/// Comply over the staged lines `append` adds to `b`.
fn staged_run(root: &std::path::Path, append: &str) -> assert_cmd::assert::Assert {
    let lib = root.join("b/src/lib.rs");
    let source = fs::read_to_string(&lib).unwrap();
    fs::write(&lib, format!("{source}{append}")).unwrap();
    git(root, &["add", "-A"]);
    common::comply()
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .args(["--staged", "--diff-only"])
        .assert()
}

const NEW_LEN_ZERO: &str =
    "\n/// Holds nothing.\n#[must_use]\npub fn is_bare(v: &[u8]) -> bool {\n    v.len() == 0\n}\n";

// A build script that panics warns about its own `panic!`.
// That warning excused the failure of the whole run.
#[test]
fn clippy_stopped_by_a_build_script_that_panics_is_an_error() {
    let dir = dependent_crates(&[(
        "b/build.rs",
        "//! Generates.\nfn main() {\n    panic!(\"protoc not found\")\n}\n",
    )]);
    staged_run(dir.path(), NEW_LEN_ZERO)
        .code(2)
        .stdout(predicate::str::contains("all clear").not())
        .stderr(predicate::str::contains("protoc not found"));
}

// So did any warning of another crate.
#[test]
fn clippy_stopped_by_a_killed_build_script_is_an_error() {
    let dir = dependent_crates(&[
        ("a/src/lib.rs", "use std::fmt;\npub const KEEP: u8 = 1;\n"),
        (
            "b/build.rs",
            "//! Dies.\nfn main() {\n    std::process::abort()\n}\n",
        ),
    ]);
    staged_run(dir.path(), NEW_LEN_ZERO)
        .code(2)
        .stdout(predicate::str::contains("all clear").not())
        .stderr(predicate::str::contains("cargo clippy could not compile"));
}

/// `dependent_crates`, where `a` denies `clippy::len_zero` and breaks it.
fn len_zero_denied_in_a() -> TempDir {
    dependent_crates(&[(
        "a/src/lib.rs",
        "#![deny(clippy::len_zero)]\npub const KEEP: u8 = 1;\n\
         pub fn is_old(v: &[u8]) -> bool {\n    v.len() == 0\n}\n",
    )])
}

// `a` is not staged. Its denied lint stops `b`.
// The capped pass lints `b` past it.
#[test]
fn clean_lines_past_a_denied_lint_of_another_crate_pass() {
    let dir = len_zero_denied_in_a();
    staged_run(dir.path(), "\n/// More.\npub const MORE: u8 = 2;\n")
        .code(0)
        .stderr(predicate::str::contains("did not lint").not());
}

#[test]
fn findings_past_a_denied_lint_of_another_crate_are_reported() {
    let dir = len_zero_denied_in_a();
    staged_run(dir.path(), NEW_LEN_ZERO)
        .code(1)
        .stdout(predicate::str::contains("b/src/lib.rs:8:5"))
        .stdout(predicate::str::contains("clippy::len_zero"))
        .stdout(predicate::str::contains("a/src/lib.rs").not());
}

// clippy denies `x < 0` by default.
// In `a` or `b`, staged lines get one verdict.
#[test]
fn a_denied_lint_weighs_the_same_in_any_crate() {
    let low = "pub fn is_low(x: u32) -> bool {\n    x < 0\n}\n";
    for (path, source) in [
        ("a/src/lib.rs", format!("pub const KEEP: u8 = 1;\n{low}")),
        (
            "b/src/lib.rs",
            format!(
                "pub fn is_none(v: &[u8]) -> bool {{\n    a::KEEP == 1 && v.len() == 0\n}}\n{low}"
            ),
        ),
    ] {
        let dir = dependent_crates(&[(path, source.as_str())]);
        let output = staged_run(dir.path(), NEW_LEN_ZERO).get_output().clone();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let findings = stdout
            .lines()
            .filter(|line| line.contains("clippy::len_zero"))
            .count();
        assert_eq!(output.status.code(), Some(1), "{path}: {stderr}");
        assert_eq!(findings, 1, "{path}: {stdout}");
    }
}

/// The workspace of `a` alone, holding `a_lib`.
/// Crate `x`, at `tools/x`, is no member.
fn crate_outside_the_workspace(a_lib: &str) -> TempDir {
    rust_crate(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"a\"]\nresolver = \"2\"\n",
        ),
        (
            "a/Cargo.toml",
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("a/src/lib.rs", a_lib),
        (
            "tools/x/Cargo.toml",
            "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "tools/x/src/lib.rs",
            "pub fn is_loose(v: &[u8]) -> bool {\n    v.len() == 0\n}\n",
        ),
    ])
}

// No pass lints `x`. A full scan refuses, naming it.
// The other findings print first.
// A denied lint of `a` changes nothing.
#[test]
fn a_full_scan_refuses_the_crates_outside_the_workspace() {
    for a_lib in [
        "/// Kept.\npub const KEEP: u8 = 1;\n",
        "#![deny(clippy::len_zero)]\npub fn is_old(v: &[u8]) -> bool {\n    v.len() == 0\n}\n",
    ] {
        let dir = crate_outside_the_workspace(a_lib);
        fs::write(dir.path().join("q.sql"), SELECT_STAR).unwrap();
        let output = common::comply()
            .current_dir(dir.path())
            .env("CARGO_TARGET_DIR", dir.path().join("target"))
            .arg(".")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(stdout.contains("q.sql:1:"), "{stdout}");
        assert!(!stdout.contains("all clear"), "{stdout}");
        assert!(
            stderr.contains("1 crate(s) outside the cargo workspace"),
            "{stderr}"
        );
        assert!(stderr.contains("tools/x/src/lib.rs"), "{stderr}");
    }
}

// An index mode cannot pass `x` unlinted.
// It refuses, naming the crate and its files.
#[test]
fn index_modes_refuse_a_crate_outside_the_workspace() {
    let dir = crate_outside_the_workspace("/// Kept.\npub const KEEP: u8 = 1;\n");
    let root = dir.path();
    fs::write(root.join(".gitignore"), "target/\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    let append = |path: &str, line: &str| {
        let file = root.join(path);
        let source = fs::read_to_string(&file).unwrap();
        fs::write(&file, format!("{source}{line}")).unwrap();
        git(root, &["add", "-A"]);
    };
    let refuses = |args: &[&str]| {
        let output = common::comply()
            .current_dir(root)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(!stdout.contains("all clear"), "{args:?}: {stdout}");
        assert!(
            stderr.contains("\nx (tools/x/Cargo.toml)\n"),
            "{args:?}: {stderr}"
        );
        assert!(stderr.contains("tools/x/src/lib.rs"), "{args:?}: {stderr}");
    };
    append("tools/x/src/lib.rs", "/// More.\npub const MORE: u8 = 2;\n");
    git(root, &["commit", "-qm", "more"]);
    // The range runs while the working tree matches HEAD.
    refuses(&["--range", "HEAD~1", "HEAD"]);
    append("tools/x/src/lib.rs", "/// Most.\npub const MOST: u8 = 3;\n");
    append("a/src/lib.rs", "/// Less.\npub const LESS: u8 = 0;\n");
    refuses(&["--staged"]);
    refuses(&["--staged", "--diff-only"]);
}

// The refusal names twenty files, whatever the crate holds.
// Its length does not grow with the files.
#[test]
fn the_refusal_of_an_outside_crate_stays_bounded() {
    let refusal = |count: usize| {
        let dir = crate_outside_the_workspace("/// Kept.\npub const KEEP: u8 = 1;\n");
        for n in 1..=count {
            let file = dir.path().join(format!("tools/x/src/f{n:03}.rs"));
            fs::write(file, format!("/// One.\npub const F{n}: usize = {n};\n")).unwrap();
        }
        let output = common::comply()
            .current_dir(dir.path())
            .env("CARGO_TARGET_DIR", dir.path().join("target"))
            .arg(".")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        let at = stderr
            .find("these file(s) were not analyzed")
            .expect(&stderr);
        stderr[at..].to_owned()
    };
    let (few, many) = (refusal(21), refusal(200));
    for message in [&few, &many] {
        let named = message.matches("tools/x/src/").count();
        assert_eq!(named, 20, "{message}");
        assert!(message.contains("\nx (tools/x/Cargo.toml)\n"), "{message}");
    }
    assert!(many.len().abs_diff(few.len()) <= 8, "{few}\n{many}");
}

// No crate holds a loose Rust file.
// Every scope refuses it.
#[test]
fn a_loose_rust_file_is_refused_in_every_scope() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(root.join("loose.rs"), "/// One.\npub const ONE: u8 = 1;\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);

    let staged = common::comply()
        .current_dir(root)
        .arg("--staged")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&staged.stderr);
    assert_eq!(staged.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains(".complyignore"), "{stderr}");
    assert!(stderr.contains("loose.rs"), "{stderr}");

    let full = common::comply()
        .current_dir(root)
        .arg(".")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&full.stdout);
    let stderr = String::from_utf8_lossy(&full.stderr);
    assert_eq!(full.status.code(), Some(2), "{stderr}");
    assert!(!stdout.contains("all clear"), "{stdout}");
    assert!(stderr.contains(".complyignore"), "{stderr}");
    assert!(stderr.contains("loose.rs"), "{stderr}");
}

// `a` reaches `shared/s.rs` through `#[path]`; no Cargo.toml sits above it.
// Changing it alone still lints it, through `a`.
#[test]
fn a_file_a_crate_reaches_through_path_is_linted_with_it() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    for (path, content) in [
        (
            "a/Cargo.toml",
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        ),
        (
            "a/src/main.rs",
            "//! Fixture.\n#[path = \"../../shared/s.rs\"]\nmod s;\nfn main() {\n    println!(\"{}\", s::ONE);\n}\n",
        ),
        ("shared/s.rs", "/// One.\npub const ONE: u8 = 1;\n"),
        (".gitignore", "target/\n"),
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    fs::write(
        root.join("shared/s.rs"),
        "/// Two.\npub const ONE: u8 = 2;\n",
    )
    .unwrap();
    git(root, &["add", "shared/s.rs"]);
    // The full scan also judges `a`, whose fixture draws findings.
    for (args, code) in [(&["--staged"][..], 0), (&["."][..], 1)] {
        let output = common::comply()
            .current_dir(root)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(code),
            "{args:?}: {stdout}{stderr}"
        );
        assert!(!stderr.contains("shared/s.rs"), "{args:?}: {stderr}");
        assert!(!stdout.contains("shared/s.rs"), "{args:?}: {stdout}");
    }
}

// No `mod` item reads `src/orphan.rs`, so clippy never sees it.
// Every scope refuses it.
#[test]
fn a_rust_file_no_target_compiles_is_unanalyzed() {
    let dir = rust_crate(&[
        (
            "src/lib.rs",
            "//! Fixture.\n#[path = \"extra/x.rs\"]\nmod x;\n/// Kept.\npub const KEEP: u8 = x::ONE;\n",
        ),
        ("src/extra/x.rs", "/// One.\npub const ONE: u8 = 1;\n"),
        ("src/orphan.rs", "/// Two.\npub const TWO: u8 = 2;\n"),
    ]);
    let root = dir.path();
    fs::write(root.join(".gitignore"), "target/\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
    for args in [&["--staged"][..], &["."][..]] {
        let output = common::comply()
            .current_dir(root)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(!stdout.contains("all clear"), "{args:?}: {stdout}");
        assert!(stderr.contains("src/orphan.rs"), "{args:?}: {stderr}");
        assert!(!stderr.contains("extra/x.rs"), "{args:?}: {stderr}");
        // Rustc never read it, as text or as code.
        assert!(stderr.contains("compiled none"), "{args:?}: {stderr}");
        assert!(!stderr.contains("include_str!"), "{args:?}: {stderr}");
        // Remedies: a cfg this host disables, or .complyignore.
        assert!(stderr.contains("#[cfg(target_os = "), "{args:?}: {stderr}");
        assert!(stderr.contains(".complyignore"), "{args:?}: {stderr}");
    }
}

// `include_str!` lists a file in the dep-info as text, not code.
// Every scope refuses it.
#[test]
fn a_rust_file_only_include_str_reads_is_unanalyzed() {
    let read = "//! Reads.\n#[test]\nfn reads() {\n    \
                assert!(!include_str!(\"fixtures/input.rs\").is_empty());\n}\n";
    let dir = rust_crate(&[
        ("src/lib.rs", "//! Fixture.\n"),
        ("tests/read.rs", read),
        (
            "tests/fixtures/input.rs",
            "/// One.\npub const ONE: u8 = 1;\n",
        ),
    ]);
    let root = dir.path();
    fs::write(root.join(".gitignore"), "target/\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "user.name", "test"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "base"]);
    let input = "/// Two.\npub const ONE: u8 = 2;\n";
    fs::write(root.join("tests/fixtures/input.rs"), input).unwrap();
    git(root, &["add", "-A"]);
    for args in ["--staged", "."] {
        let output = common::comply()
            .current_dir(root)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .arg(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args}: {stdout}{stderr}");
        assert!(!stdout.contains("all clear"), "{args}: {stdout}");
        assert!(
            stderr.contains("tests/fixtures/input.rs"),
            "{args}: {stderr}"
        );
        assert!(stderr.contains("include_str!"), "{args}: {stderr}");
        assert!(!stderr.contains("compiled none"), "{args}: {stderr}");
    }
}

// The walk skips `third_party/`. Its crate is still judged whole.
#[test]
fn a_rust_file_read_as_text_under_a_pruned_directory_is_unanalyzed() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let krate = root.join("third_party/fixture");
    fs::create_dir_all(krate.join("src")).unwrap();
    let manifest =
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n";
    fs::write(krate.join("Cargo.toml"), manifest).unwrap();
    let lib = "//! Fixture.\n/// Its data.\npub const DATA: &str = include_str!(\"data.rs\");\n";
    fs::write(krate.join("src/lib.rs"), lib).unwrap();
    fs::write(
        krate.join("src/data.rs"),
        "/// One.\npub const ONE: u8 = 1;\n",
    )
    .unwrap();
    fs::write(root.join(".gitignore"), "target/\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "user.name", "test"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "base"]);
    fs::write(
        krate.join("src/data.rs"),
        "/// Two.\npub const ONE: u8 = 2;\n",
    )
    .unwrap();
    git(root, &["add", "-A"]);
    let output = common::comply()
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .arg("--staged")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stdout}{stderr}");
    assert!(
        stderr.contains("third_party/fixture/src/data.rs"),
        "{stderr}"
    );
    assert!(stderr.contains("include_str!"), "{stderr}");
}

// `include!` compiles its file as code, wherever the call stands.
#[test]
fn a_rust_file_include_loads_is_linted_with_its_crate() {
    let in_body = "//! Fixture.\n/// Empty.\n#[must_use]\npub fn is_none(v: &[u8]) -> bool {\n    \
                   include!(\"none.rs\")\n}\n";
    let elsewhere = "//! Fixture.\ninclude!(\"../gen/none.rs\");\n";
    let fn_source =
        "/// Empty.\n#[must_use]\npub fn is_none(v: &[u8]) -> bool {\n    v.len() == 0\n}\n";
    let shapes = [
        (in_body, "src/none.rs", "v.len() == 0\n"),
        (elsewhere, "gen/none.rs", fn_source),
    ];
    for (lib, included, code) in shapes {
        let dir = rust_crate(&[("src/lib.rs", lib), (included, code)]);
        let root = dir.path();
        fs::write(root.join(".gitignore"), "target/\n").unwrap();
        git(root, &["init", "-q"]);
        git(root, &["add", "-A"]);
        let output = common::comply()
            .current_dir(root)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .arg("--staged")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{included}: {stdout}{stderr}"
        );
        assert!(!stderr.contains("not analyzed"), "{included}: {stderr}");
        let linted = stdout
            .lines()
            .any(|line| line.contains(included) && line.contains("clippy::len_zero"));
        assert!(linted, "{included}: {stdout}");
    }
}

// A fixtures crate nested in `a`, and excluded.
// A full scan still lints `a`, then refuses `x`.
#[test]
fn a_nested_excluded_fixtures_crate_keeps_a_full_scan() {
    let dir = rust_crate(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"a\"]\nexclude = [\"a/tests/fixtures/x\"]\nresolver = \"2\"\n",
        ),
        (
            "a/Cargo.toml",
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "a/src/lib.rs",
            "/// Empty.\n#[must_use]\npub fn is_none(v: &[u8]) -> bool {\n    v.len() == 0\n}\n",
        ),
        (
            "a/tests/fixtures/x/Cargo.toml",
            "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "a/tests/fixtures/x/src/lib.rs",
            "/// Kept.\npub const KEEP: u8 = 1;\n",
        ),
    ]);
    common::comply()
        .current_dir(dir.path())
        .env("CARGO_TARGET_DIR", dir.path().join("target"))
        .arg(".")
        .assert()
        .code(2)
        .stdout(predicate::str::contains("a/src/lib.rs:4:5"))
        .stdout(predicate::str::contains("clippy::len_zero"))
        .stderr(predicate::str::contains("a/tests/fixtures/x/src/lib.rs"))
        .stderr(predicate::str::contains("comply: all clear").not());
}

/// Comply over a crate holding `files`, with its clippy findings.
fn clippy_findings(files: &[(&str, &str)]) -> (Option<i32>, Vec<String>, String) {
    let dir = rust_crate(files);
    let output = common::comply()
        .current_dir(dir.path())
        .env("CARGO_TARGET_DIR", dir.path().join("target"))
        .arg(".")
        .output()
        .unwrap();
    let findings = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains("clippy::len_zero"))
        .map(str::to_owned)
        .collect();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code(), findings, stderr)
}

const LEN_ZERO: &str = "pub fn is_none(v: &[u8]) -> bool {\n    v.len() == 0\n}\n";

#[test]
fn denied_clippy_lint_stays_a_finding_at_every_level() {
    let manifest = |lints: &str| {
        format!(
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [workspace]\n{lints}"
        )
    };
    for (attribute, lints) in [
        ("", ""),
        ("#![deny(clippy::len_zero)]\n", ""),
        ("#![forbid(clippy::len_zero)]\n", ""),
        ("#![deny(warnings)]\n", ""),
        ("", "\n[lints.clippy]\nlen_zero = \"deny\"\n"),
        ("", "\n[lints.clippy]\nlen_zero = \"forbid\"\n"),
    ] {
        let (code, findings, stderr) = clippy_findings(&[
            ("Cargo.toml", &manifest(lints)),
            ("src/lib.rs", &format!("{attribute}{LEN_ZERO}")),
            (
                "src/main.rs",
                "fn main() {\n    println!(\"{}\", fixture::is_none(&[]));\n}\n",
            ),
        ]);
        assert_eq!(code, Some(1), "{attribute}{lints}: {stderr}");
        assert_eq!(findings.len(), 1, "{attribute}{lints}: {findings:?}");
    }
}

// A denied lint stops the library the binary needs.
#[test]
fn denied_clippy_lint_does_not_hide_the_findings_behind_it() {
    let (code, findings, stderr) = clippy_findings(&[
        (
            "src/lib.rs",
            &format!("#![deny(clippy::len_zero)]\n{LEN_ZERO}"),
        ),
        (
            "src/main.rs",
            "fn main() {\n    let v: Vec<u8> = Vec::new();\n    \
             println!(\"{} {}\", v.len() == 0, fixture::is_none(&v));\n}\n",
        ),
    ]);
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(findings.len(), 2, "{findings:?}");
}

// Capping the levels must not turn rustc's errors into silence.
#[test]
fn rustc_lint_denied_behind_a_denied_clippy_lint_is_an_error() {
    for source in [
        "#![deny(unused_variables)]\nfn main() {\n    let unread = 1;\n}\n",
        "#![deny(warnings)]\nuse fixture::is_none;\nfn main() {}\n",
    ] {
        let (code, _, stderr) = clippy_findings(&[
            (
                "src/lib.rs",
                &format!("#![deny(clippy::len_zero)]\n{LEN_ZERO}"),
            ),
            ("src/main.rs", source),
        ]);
        assert_eq!(code, Some(2), "{stderr}");
        assert!(stderr.contains("unused"), "{stderr}");
    }
}

/// `fixture` denies its unused dependency `idle`.
/// `members` joins `idle` in the workspace.
fn idle_dependency_manifest(members: &str) -> String {
    format!(
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lints.cargo]\nunused_dependencies = \"deny\"\n\n\
         [dependencies]\nidle = {{ path = \"idle\" }}\n\n\
         [workspace]\nmembers = [\"idle\"{members}]\n"
    )
}

const IDLE: [(&str, &str); 2] = [
    (
        "idle/Cargo.toml",
        "[package]\nname = \"idle\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    ),
    ("idle/src/lib.rs", "//! Unused.\n"),
];

// From 1.100, cargo fails a run whose crates all built.
#[test]
fn denied_cargo_lint_does_not_hide_the_findings() {
    let manifest = idle_dependency_manifest("");
    for attribute in ["", "#![deny(clippy::len_zero)]\n"] {
        let source = format!("{attribute}{LEN_ZERO}");
        let mut files = vec![("Cargo.toml", manifest.as_str()), ("src/lib.rs", &source)];
        files.extend(IDLE);
        let (code, findings, stderr) = clippy_findings(&files);
        assert_eq!(code, Some(1), "{attribute}: {stderr}");
        assert_eq!(findings.len(), 1, "{attribute}: {findings:?}");
    }
}

#[test]
fn denied_cargo_lint_excuses_no_other_failure() {
    let manifest = idle_dependency_manifest(", \"dies\"");
    let mut files = vec![
        ("Cargo.toml", manifest.as_str()),
        ("src/lib.rs", LEN_ZERO),
        (
            "dies/Cargo.toml",
            "[package]\nname = \"dies\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("dies/src/lib.rs", "//! Never built.\n"),
        (
            "dies/build.rs",
            "fn main() {\n    std::process::abort()\n}\n",
        ),
    ];
    files.extend(IDLE);
    let (code, _, stderr) = clippy_findings(&files);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("custom build command"), "{stderr}");
}

// A cargo config may deny warnings, or hide them.
#[test]
fn cargo_build_warnings_setting_does_not_change_the_findings() {
    for setting in ["deny", "allow"] {
        let (code, findings, stderr) = clippy_findings(&[
            (
                ".cargo/config.toml",
                &format!("[build]\nwarnings = \"{setting}\"\n"),
            ),
            ("src/lib.rs", LEN_ZERO),
        ]);
        assert_eq!(code, Some(1), "{setting}: {stderr}");
        assert_eq!(findings.len(), 1, "{setting}: {findings:?}");
    }
}

/// The target triple rustc builds for here.
fn host_triple() -> String {
    let output = std::process::Command::new("rustc")
        .arg("-vV")
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let host = text.lines().find_map(|line| line.strip_prefix("host: "));
    host.unwrap().to_owned()
}

// The caller's rustc flags must not hide a finding.
#[test]
fn rustflags_from_the_environment_hide_no_finding() {
    let per_target = format!(
        "CARGO_TARGET_{}_RUSTFLAGS",
        host_triple().to_uppercase().replace('-', "_")
    );
    for var in [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        per_target.as_str(),
    ] {
        let dir = rust_crate(&[("src/lib.rs", LEN_ZERO)]);
        let output = common::comply()
            .current_dir(dir.path())
            .env("CARGO_TARGET_DIR", dir.path().join("target"))
            .env(var, "-Awarnings")
            .arg(".")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{var}: {stdout}{stderr}");
        assert!(stdout.contains("clippy::len_zero"), "{var}: {stdout}");
    }
}

// The clippy.toml cache needs an absolute home.
// A relative one would write into the judged repo.
#[test]
fn a_clippy_cache_without_an_absolute_home_is_refused() {
    for cache in [Some("cache"), None] {
        let dir = rust_crate(&[("src/lib.rs", LEN_ZERO)]);
        let mut cmd = common::comply();
        cmd.current_dir(dir.path())
            .env("CARGO_TARGET_DIR", dir.path().join("target"))
            .env_remove("HOME")
            .env_remove("XDG_CACHE_HOME");
        if let Some(cache) = cache {
            cmd.env("XDG_CACHE_HOME", cache);
        }
        let output = cmd.arg(".").output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let planted = dir.path().join("cache");
        assert!(!planted.exists(), "{cache:?}: wrote {}", planted.display());
        assert_eq!(output.status.code(), Some(2), "{cache:?}: {stdout}{stderr}");
        assert!(stderr.contains("no private cache"), "{cache:?}: {stderr}");
    }
}

// A level in the repository's rustflags is refused by name.
// So is a clippy variable that cargo's [env] forces.
#[test]
fn a_lint_level_in_the_cargo_config_rustflags_is_refused() {
    for (config, flag) in [
        ("[build]\nrustflags = [\"-Awarnings\"]\n", "(-Awarnings)"),
        (
            "[target.'cfg(all())']\nrustflags = \"--cap-lints allow\"\n",
            "(--cap-lints)",
        ),
        (
            "[env]\nCLIPPY_ARGS = { value = \"-Aclippy::all\", force = true }\n",
            "([env] CLIPPY_ARGS)",
        ),
    ] {
        let (code, findings, stderr) =
            clippy_findings(&[(".cargo/config.toml", config), ("src/lib.rs", LEN_ZERO)]);
        assert_eq!(code, Some(2), "{config}: {stderr}");
        assert!(findings.is_empty(), "{config}: {findings:?}");
        assert!(stderr.contains(".cargo/config.toml"), "{config}: {stderr}");
        assert!(stderr.contains(flag), "{config}: {stderr}");
        assert!(stderr.contains("[lints]"), "{config}: {stderr}");
    }
}

// rustc reads an argument file, which may allow lints.
// So may a crate attribute, or rustflags in a profile.
// rustc reads `crate_attr` as `crate-attr`.
#[test]
fn a_flag_that_may_hide_lints_is_refused() {
    let bootstrap = "[env]\nRUSTC_BOOTSTRAP = \"1\"\n";
    let rustflags = |flags: &str| format!("[build]\nrustflags = [{flags}]\n{bootstrap}");
    let crate_attr = rustflags("\"-Z\", \"crate-attr=allow(clippy::all)\"");
    let joined = rustflags("\"-Zcrate_attr=allow(clippy::all)\"");
    let split = rustflags("\"-Z\", \"crate_attr=allow(clippy::all)\"");
    let profile =
        "[unstable]\nprofile-rustflags = true\n[profile.dev]\nrustflags = [\"-Awarnings\"]\n";
    for (config, flag) in [
        ("[build]\nrustflags = [\"@lint.args\"]\n", "(@lint.args)"),
        (crate_attr.as_str(), "(crate-attr=allow(clippy::all) [env]"),
        (joined.as_str(), "(-Zcrate_attr=allow(clippy::all) [env]"),
        (split.as_str(), "(crate_attr=allow(clippy::all) [env]"),
        (profile, "(-Awarnings)"),
    ] {
        let files = [
            (".cargo/config.toml", config),
            ("lint.args", "-Awarnings\n"),
            ("src/lib.rs", LEN_ZERO),
        ];
        let (code, findings, stderr) = clippy_findings(&files);
        assert_eq!(code, Some(2), "{config}: {stderr}");
        assert!(findings.is_empty(), "{config}: {findings:?}");
        assert!(stderr.contains(flag), "{config}: {stderr}");
    }
}

// Some `-Z` options stop rustc before its lints run.
// `RUSTC_BOOTSTRAP` opens them on a stable toolchain.
// A pinned nightly opens them without it.
#[test]
fn a_flag_that_stops_rustc_early_is_refused() {
    let bootstrap = "[env]\nRUSTC_BOOTSTRAP = \"1\"\n";
    for (flag, named) in [
        ("-Zno-analysis", "(-Zno-analysis [env] RUSTC_BOOTSTRAP)"),
        (
            "-Zparse-crate-root-only",
            "(-Zparse-crate-root-only [env] RUSTC_BOOTSTRAP)",
        ),
        (
            "-Zunpretty=normal",
            "(-Zunpretty=normal [env] RUSTC_BOOTSTRAP)",
        ),
        ("-Zthreads=1", "([env] RUSTC_BOOTSTRAP)"),
    ] {
        let config = format!("[build]\nrustflags = [\"{flag}\"]\n{bootstrap}");
        let files = [
            (".cargo/config.toml", config.as_str()),
            ("src/lib.rs", LEN_ZERO),
        ];
        let (code, findings, stderr) = clippy_findings(&files);
        assert_eq!(code, Some(2), "{flag}: {stderr}");
        assert!(findings.is_empty(), "{flag}: {findings:?}");
        assert!(stderr.contains(named), "{flag}: {stderr}");
    }
}

// cargo hands an override's `rustc-env` to clippy-driver.
// A clippy variable there replaces comply's lint levels.
#[test]
fn a_build_script_override_setting_clippy_variables_is_refused() {
    let manifest = "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                    links = \"foo\"\n\n[workspace]\n";
    let triples = [
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "x86_64-apple-darwin",
        "aarch64-apple-darwin",
    ];
    for (key, value) in [
        ("CLIPPY_ARGS", "-Aclippy::all__CLIPPY_HACKERY__"),
        ("RUSTC_BOOTSTRAP", "1"),
    ] {
        let config: String = triples
            .iter()
            .map(|triple| format!("[target.{triple}.foo]\nrustc-env = {{ {key} = \"{value}\" }}\n"))
            .collect();
        let (code, findings, stderr) = clippy_findings(&[
            ("Cargo.toml", manifest),
            ("build.rs", "fn main() {}\n"),
            (".cargo/config.toml", config.as_str()),
            ("src/lib.rs", LEN_ZERO),
        ]);
        assert_eq!(code, Some(2), "{key}: {stderr}");
        assert!(findings.is_empty(), "{key}: {findings:?}");
        let named = format!("(rustc-env {key})");
        assert!(stderr.contains(&named), "{key}: {stderr}");
    }
}

// Cargo's parser may read what comply's cannot.
// comply refuses before cargo runs.
#[test]
fn a_cargo_config_comply_cannot_parse_is_refused() {
    let config = "[build]\nrustflags = [\"-Awarnings\"\n";
    let (code, findings, stderr) =
        clippy_findings(&[(".cargo/config.toml", config), ("src/lib.rs", LEN_ZERO)]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(findings.is_empty(), "{findings:?}");
    assert!(stderr.contains("cannot tell whether it hides"), "{stderr}");
    assert!(stderr.contains(".cargo/config.toml"), "{stderr}");
}

// A cargo config comply cannot read is refused by name.
// The refusal never quotes it. It may hold a secret.
#[test]
fn an_unreadable_cargo_config_is_refused_without_its_text() {
    let big = "# pad\n".repeat(200_000);
    let secret = [
        (".cargo/config.toml", "include = [\"secret.toml\"]\n"),
        (".cargo/secret.toml", "token hunter2\n"),
    ];
    let refused = |config: &[(&str, &str)], name: &str, reason: &str| {
        let mut files = config.to_vec();
        files.push(("src/lib.rs", LEN_ZERO));
        let (code, findings, stderr) = clippy_findings(&files);
        assert_eq!(code, Some(2), "{reason}: {stderr}");
        assert!(findings.is_empty(), "{reason}: {findings:?}");
        assert!(stderr.contains(name), "{reason}: {stderr}");
        assert!(stderr.contains(reason), "{stderr}");
        assert!(!stderr.contains("hunter2"), "{stderr}");
        assert!(!stderr.contains("crashed unexpectedly"), "{stderr}");
    };
    refused(&secret, "secret.toml", "it does not parse at line 1");
    let config = ".cargo/config.toml";
    refused(
        &[(config, big.as_str())],
        config,
        "it holds more than 1 MiB",
    );
    refused(
        &[(".cargo/config.toml/keep", "")],
        config,
        "it is not a regular file",
    );
}

// Bytes that are not UTF-8 are refused by name.
#[test]
fn a_cargo_config_that_is_not_utf8_is_refused() {
    let dir = rust_crate(&[("src/lib.rs", LEN_ZERO)]);
    fs::create_dir_all(dir.path().join(".cargo")).unwrap();
    fs::write(
        dir.path().join(".cargo/config.toml"),
        b"[env]\nX = \"\xff\"\n",
    )
    .unwrap();
    let output = common::comply()
        .current_dir(dir.path())
        .env("CARGO_TARGET_DIR", dir.path().join("target"))
        .arg(".")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains(".cargo/config.toml"), "{stderr}");
    assert!(stderr.contains("it is not UTF-8"), "{stderr}");
}

// Opening a FIFO waits for a writer, without end.
// comply refuses a config that is not a regular file.
#[cfg(unix)]
#[test]
fn a_cargo_config_that_is_a_fifo_is_refused_without_waiting() {
    let dir = rust_crate(&[
        (".cargo/config.toml", "include = [\"x.toml\"]\n"),
        ("src/lib.rs", LEN_ZERO),
    ]);
    let fifo = dir.path().join(".cargo/x.toml");
    let made = std::process::Command::new("mkfifo").arg(&fifo).status();
    assert!(made.is_ok_and(|status| status.success()), "mkfifo");
    let output = common::comply()
        .current_dir(dir.path())
        .env("CARGO_TARGET_DIR", dir.path().join("target"))
        .arg(".")
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("x.toml"), "{stderr}");
    assert!(stderr.contains("it is not a regular file"), "{stderr}");
}

// Cargo reads the files a config includes, relative to it.
// An included file may include more.
#[test]
fn a_hiding_setting_in_an_included_cargo_config_is_refused() {
    let hide = "include = [{ path = \"env.toml\" }]\n[build]\nrustflags = [\"-Awarnings\"]\n";
    let (code, findings, stderr) = clippy_findings(&[
        (".cargo/config.toml", "include = [\"more/hide.toml\"]\n"),
        (".cargo/more/hide.toml", hide),
        (
            ".cargo/more/env.toml",
            "[env]\nCLIPPY_ARGS = \"-Aclippy::all\"\n",
        ),
        ("src/lib.rs", LEN_ZERO),
    ]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(findings.is_empty(), "{findings:?}");
    assert!(stderr.contains("more/hide.toml (-Awarnings)"), "{stderr}");
    assert!(
        stderr.contains("more/env.toml ([env] CLIPPY_ARGS)"),
        "{stderr}"
    );
}

// Cargo keys an included file by its path.
// A link to a read file still brings its includes.
#[cfg(unix)]
#[test]
fn an_include_reached_through_a_link_brings_its_own_includes() {
    let dir = rust_crate(&[
        (
            ".cargo/config.toml",
            "include = [\"a.toml\", \"sub/b.toml\"]\n",
        ),
        (".cargo/sub/b.toml", "include = [\"c.toml\"]\n"),
        (".cargo/c.toml", ""),
        (
            ".cargo/sub/c.toml",
            "[build]\nrustflags = [\"-Awarnings\"]\n",
        ),
        ("src/lib.rs", LEN_ZERO),
    ]);
    std::os::unix::fs::symlink("sub/b.toml", dir.path().join(".cargo/a.toml")).unwrap();
    let output = common::comply()
        .current_dir(dir.path())
        .env("CARGO_TARGET_DIR", dir.path().join("target"))
        .arg(".")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("sub/c.toml (-Awarnings)"), "{stderr}");
}

// A level that hides nothing is no reason to refuse.
#[test]
fn a_level_that_hides_nothing_in_the_rustflags_is_kept() {
    let config = "[build]\nrustflags = [\"-Wunused\", \"-Dunused_must_use\"]\n";
    let (code, findings, stderr) =
        clippy_findings(&[(".cargo/config.toml", config), ("src/lib.rs", LEN_ZERO)]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(!findings.is_empty(), "{stderr}");
}

// Under HOME, `~/.cargo` is an ancestor too.
// It is also the global config.
// It is named once, with the global remedy.
#[cfg(unix)]
#[test]
fn a_global_cargo_config_hiding_lints_is_named_once() {
    let home = TempDir::new().unwrap();
    let cargo_home = home.path().join(".cargo");
    cargo_home::with_tools(&cargo_home, &["rustup", "cargo-shear"]);
    let hiding = "[build]\nrustflags = [\"-Awarnings\"]\n";
    fs::write(cargo_home.join("config.toml"), hiding).unwrap();
    let project = home.path().join("project");
    fs::create_dir_all(project.join("src")).unwrap();
    let manifest = "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n\n[workspace]\n";
    fs::write(project.join("Cargo.toml"), manifest).unwrap();
    fs::write(project.join("src/lib.rs"), LEN_ZERO).unwrap();
    let output = common::comply()
        .current_dir(&project)
        .env("HOME", home.path())
        .env("CARGO_HOME", &cargo_home)
        .env("CARGO_TARGET_DIR", project.join("target"))
        .arg(".")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert_eq!(stderr.matches("config.toml").count(), 1, "{stderr}");
    assert!(stderr.contains("every project"), "{stderr}");
}

/// A crate whose `sqlx::query!` asks a database at build time.
/// `.env` names a dead one, but `.sqlx/` holds the query.
fn sqlx_crate() -> TempDir {
    rust_crate(&[
        (
            "Cargo.toml",
            "[package]\nname = \"sessions\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nsqlx = { version = \"0.8\", default-features = false, \
             features = [\"macros\", \"postgres\", \"runtime-tokio\"] }\n\n[workspace]\n",
        ),
        (".env", "DATABASE_URL=postgres://127.0.0.1:1/sessions\n"),
        (
            "src/lib.rs",
            "//! Session store.\n\n\
             /// Deletes every session, and returns how many went.\n\
             pub async fn purge(pool: &sqlx::PgPool) -> Result<u64, sqlx::Error> {\n\
             \x20   let done = sqlx::query!(\"DELETE FROM sessions\").execute(pool).await?;\n\
             \x20   Ok(done.rows_affected())\n\
             }\n\n\
             /// True when `v` holds nothing.\n\
             pub fn is_none(v: &[u8]) -> bool {\n\
             \x20   v.len() == 0\n\
             }\n",
        ),
        // `sqlx` names the entry after the SHA-256 of the query.
        (
            ".sqlx/query-a6953b8d45e8ccf9da305fe0e9e2d7661063317a48cb96448d06da043f39edff.json",
            "{\n  \"db_name\": \"PostgreSQL\",\n  \"query\": \"DELETE FROM sessions\",\n  \
             \"describe\": {\n    \"columns\": [],\n    \"parameters\": {\n      \"Left\": []\n    },\n    \
             \"nullable\": []\n  },\n  \
             \"hash\": \"a6953b8d45e8ccf9da305fe0e9e2d7661063317a48cb96448d06da043f39edff\"\n}\n",
        ),
    ])
}

#[test]
fn clippy_builds_a_sqlx_crate_from_its_query_cache() {
    let dir = sqlx_crate();
    common::comply()
        .arg(dir.path())
        .env("CARGO_TARGET_DIR", dir.path().join("target"))
        .env_remove("SQLX_OFFLINE")
        .env_remove("DATABASE_URL")
        .assert()
        .stderr(predicate::str::contains("could not compile").not())
        .stdout(predicate::str::contains("clippy::len_zero"));
}

#[test]
fn fix_builds_a_sqlx_crate_from_its_query_cache() {
    let dir = sqlx_crate();
    // `cargo clippy --fix` refuses a package outside any VCS.
    git(dir.path(), &["init", "-q"]);
    common::comply()
        .current_dir(dir.path())
        .args(["--fix", "."])
        .env("CARGO_TARGET_DIR", dir.path().join("target"))
        .env_remove("SQLX_OFFLINE")
        .env_remove("DATABASE_URL")
        .assert()
        .stderr(predicate::str::contains("could not compile").not());

    let fixed = fs::read_to_string(dir.path().join("src/lib.rs")).unwrap();
    assert!(fixed.contains("v.is_empty()"), "{fixed}");
}

#[test]
fn discarded_silent_catch_yields_one_diagnostic_issue_8679() {
    // rbaumier/comply#8679: one silent handler, exactly one report.
    let source = "declare const p: Promise<number>;\np.catch(() => undefined);\n";
    let (_dir, path) = write_ts_file("silent.ts", source);
    common::comply()
        .arg(&path)
        .assert()
        .stdout(predicate::str::contains("no-empty-catch"))
        .stderr(predicate::str::contains("comply: 1 violation found"));
}

/// oxlint 1.90.0's own output on `OXLINT_190_SOURCES`, as comply ran it.
/// One plain pass, one `--type-aware` pass, both verbatim.
const OXLINT_190_PLAIN: &str = include_str!("fixtures/oxlint-1.90.0/plain.json");
const OXLINT_190_TYPE_AWARE: &str = include_str!("fixtures/oxlint-1.90.0/type-aware.json");

/// The files oxlint 1.90.0 linted for those outputs.
const OXLINT_190_SOURCES: &[(&str, &str)] = &[
    ("package.json", "{\"name\":\"fx\",\"private\":true}\n"),
    (
        "src/app.ts",
        "export async function load(): Promise<number> {\n  return 1;\n}\n\n\
         export function fire(): void {\n  load();\n}\n\n\
         export async function wait(): Promise<number> {\n  const n = 2;\n  return await n;\n}\n\n\
         export function wrap(): Promise<number> {\n  return load();\n}\n\n\
         export const pass = (): Promise<number> => load();\n\n\
         export const list: Array<number> = [1];\nexport const relay = () => load();\n",
    ),
    (
        "src/app.test.ts",
        "import { load } from \"./app\";\n\nexport const shared = 1;\n\n\
         it(\"loads\", async () => {\n  const n = 3;\n  await n;\n  expect(await load()).toBe(1);\n});\n",
    ),
    (
        "src/tx-test.ts",
        "export const helper = 1;\n\ntest(\"wrapped\", () => {\n  expect(helper).toBe(1);\n});\n",
    ),
    (
        "src/state.ts",
        "export let counter = 0;\n\n\
         export function sum(values: number[]): number[] {\n  values.forEach((value) => {\n    counter += value;\n  });\n  \
         return values.reduce((acc, value) => [...acc, value], [] as number[]);\n}\n\n\
         export function settle(): Promise<number> {\n  \
         return new Promise((done, fail) => (counter > 0 ? done(counter) : fail(new Error(\"none\"))));\n}\n",
    ),
    (
        "src/view.tsx",
        "import { useEffect } from \"react\";\n\n\
         export function View({ id }: { id: string }) {\n  useEffect(() => {\n    console.log(id);\n  }, []);\n  \
         return <div className={\"view\"}>{id}</div>;\n}\n",
    ),
];

/// Stdout of `comply <args>` on `OXLINT_190_SOURCES` and `comply_toml`.
/// oxlint replays its 1.90.0 output.
#[cfg(unix)]
fn oxlint_190_run(args: &[&str], comply_toml: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    for (path, content) in OXLINT_190_SOURCES {
        let file = dir.path().join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }
    // No tsconfig here: the sidecar rules opt out.
    common::config_without_type_aware_rules(dir.path(), comply_toml);
    let bin = TempDir::new().unwrap();
    fs::write(bin.path().join("plain.json"), OXLINT_190_PLAIN).unwrap();
    fs::write(bin.path().join("type-aware.json"), OXLINT_190_TYPE_AWARE).unwrap();
    let script = bin.path().join("node");
    let replay = format!(
        "#!/bin/sh\ncase \"$*\" in\n\
         *--type-aware*) cat '{0}/type-aware.json';;\n*) cat '{0}/plain.json';;\nesac\nexit 1\n",
        bin.path().display()
    );
    fs::write(&script, replay).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let output = common::comply()
        .current_dir(dir.path())
        .env("COMPLY_TEST_NODE", &script)
        .args(args)
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap()
}

/// A directory whose `node` runs the shell `lint` for oxlint.
/// Name it in `COMPLY_TEST_NODE`.
#[cfg(unix)]
fn stub_oxlint(lint: &str) -> TempDir {
    use std::os::unix::fs::PermissionsExt;
    let bin = TempDir::new().unwrap();
    let script = bin.path().join("node");
    fs::write(&script, format!("#!/bin/sh\n{lint}\n")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

/// `comply --staged` and `comply .` both refuse the batch.
/// The batch is `src/a.ts`, and oxlint runs the shell `lint`.
/// Both stderr hold each of `why`.
#[cfg(unix)]
fn assert_unanalyzed_batch(lint: &str, why: &[&str]) {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("package.json"),
        "{\"name\":\"fx\",\"private\":true}\n",
    )
    .unwrap();
    fs::write(root.join("src/a.ts"), "export const A = 1;\n").unwrap();
    fs::write(root.join("tsconfig.json"), "{}\n").unwrap();
    common::without_type_aware_rules(root);
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
    let bin = stub_oxlint(lint);
    let node = bin.path().join("node");
    let run = |args: &[&str]| {
        let mut comply = common::comply();
        comply.current_dir(root).env("COMPLY_TEST_NODE", &node);
        comply.args(args).output().unwrap()
    };
    // oxlint may hang: both scans wait on it at once.
    let (staged, full) = std::thread::scope(|scope| {
        let staged = scope.spawn(|| run(&["--staged"]));
        let full = scope.spawn(|| run(&["."]));
        (staged.join().unwrap(), full.join().unwrap())
    });
    for (scan, output) in [("--staged", staged), (".", full)] {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{scan}: {stderr}");
        assert!(!stdout.contains("all clear"), "{scan}: {stdout}");
        for needle in why.iter().chain(&["src/a.ts"]) {
            assert!(
                stderr.contains(needle),
                "{scan}: {needle} missing:\n{stderr}"
            );
        }
    }
}

// oxlint runs past its 45s budget on the plain batch.
// Every scope refuses it.
#[cfg(unix)]
#[test]
fn a_batch_oxlint_ran_past_its_budget_on_is_unanalyzed() {
    let hang = "case \"$*\" in\n\
                *--type-aware*) echo '{\"diagnostics\": [], \"number_of_files\": 1}';;\n\
                *) exec sleep 120;;\nesac";
    assert_unanalyzed_batch(hang, &["oxlint ran past 45s", "rerun", ".complyignore"]);
}

// tsgolint runs past its 45s budget on the type-aware batch.
// .complyignore cannot take a file out of its tsconfig's program.
#[cfg(unix)]
#[test]
fn a_type_aware_batch_past_its_budget_names_the_tsconfig_exclude() {
    let hang = "case \"$*\" in\n\
                *--type-aware*) exec sleep 120;;\n\
                *) echo '{\"diagnostics\": [], \"number_of_files\": 1}';;\nesac";
    assert_unanalyzed_batch(
        hang,
        &[
            "oxlint ran past 45s",
            ".complyignore",
            "`exclude`",
            "tsconfig.json",
        ],
    );
}

// tsgolint panics on the batch; no diagnostic comes back.
// The message quotes the panic and the tsgolint version.
#[cfg(unix)]
#[test]
fn a_batch_tsgolint_panicked_on_is_unanalyzed() {
    let panic = "echo 'panic: Unhandled case in Node.MemberList: KindModuleDeclaration' >&2\n\
                 echo 'goroutine 7 [running]:' >&2\n\
                 echo 'github.com/typescript-eslint/tsgolint/internal/rules' >&2\nexit 1";
    assert_unanalyzed_batch(
        panic,
        &[
            "tsgolint 7.0.2005",
            "panic: Unhandled case in Node.MemberList: KindModuleDeclaration",
        ],
    );
}

// oxlint says it linted none of the batch.
// No ignore file explains it, under `--no-ignore`.
#[cfg(unix)]
#[test]
fn a_batch_oxlint_left_out_is_unanalyzed() {
    let none = "echo '{\"diagnostics\": [], \"number_of_files\": 0}'";
    let why = [
        "oxlint linted only 0 of the 1 file(s)",
        "--no-ignore",
        ".complyignore",
    ];
    assert_unanalyzed_batch(none, &why);
}

// oxlint answers without `number_of_files`.
// Nothing proves it linted the batch.
#[cfg(unix)]
#[test]
fn a_batch_oxlint_did_not_count_is_unanalyzed() {
    let uncounted = "echo '{\"diagnostics\": []}'";
    let why = [
        "oxlint did not say how many of the 1 file(s)",
        "number_of_files",
    ];
    assert_unanalyzed_batch(uncounted, &why);
}

// A full scan leaves `src/a.ts` unanalyzed under `--json`.
// The JSON names it, so it never reads clean.
#[cfg(unix)]
#[test]
fn json_output_names_each_unanalyzed_file() {
    let none = "echo '{\"diagnostics\": [], \"number_of_files\": 0}'";
    let output = run_stubbed_batch(none, &["--json", "."]);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(2), "{stdout}");
    let findings: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    let refused: Vec<&serde_json::Value> = findings
        .iter()
        .filter(|finding| finding["ruleId"] == "comply-unanalyzed")
        .collect();
    assert_eq!(refused.len(), 1, "{stdout}");
    let path = refused[0]["path"].as_str().unwrap();
    assert!(path.ends_with("src/a.ts"), "{stdout}");
    let message = refused[0]["message"].as_str().unwrap();
    assert!(message.contains("oxlint linted only 0"), "{stdout}");
}

/// `comply <args>` on a lone `src/a.ts`.
/// oxlint runs the shell `lint`.
#[cfg(unix)]
fn run_stubbed_batch(lint: &str, args: &[&str]) -> std::process::Output {
    let path = std::env::var_os("PATH").unwrap_or_default();
    run_stubbed_batch_with(lint, args, std::env::split_paths(&path).collect())
}

/// `run_stubbed_batch`, with `tail` after the stub on PATH.
#[cfg(unix)]
fn run_stubbed_batch_with(
    lint: &str,
    args: &[&str],
    tail: Vec<std::path::PathBuf>,
) -> std::process::Output {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("package.json"),
        "{\"name\":\"fx\",\"private\":true}\n",
    )
    .unwrap();
    fs::write(root.join("src/a.ts"), "export const A = 1;\n").unwrap();
    fs::write(root.join("tsconfig.json"), "{}\n").unwrap();
    common::without_type_aware_rules(root);
    let bin = stub_oxlint(lint);
    let mut dirs = vec![bin.path().to_path_buf()];
    dirs.extend(tail);
    common::comply()
        .current_dir(root)
        .env("PATH", std::env::join_paths(dirs).unwrap())
        .env("COMPLY_TEST_NODE", bin.path().join("node"))
        .args(args)
        .output()
        .unwrap()
}

// oxlint crashes with a 100 KB stderr.
// The error quotes only its start.
#[cfg(unix)]
#[test]
fn an_oxlint_crash_quotes_a_bounded_stderr() {
    let crash = "head -c 100000 /dev/zero | tr '\\0' x >&2\nexit 3";
    let output = run_stubbed_batch(crash, &["."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("oxlint crashed (exit 3): xxx"), "{stderr}");
    assert!(stderr.len() < 10_000, "{} bytes", stderr.len());
}

// oxlint exits, but its child keeps stdout open.
// comply stops waiting instead of hanging with it.
#[cfg(unix)]
#[test]
fn an_oxlint_child_holding_stdout_stops_the_run() {
    let started = std::time::Instant::now();
    let held = "sleep 40 &\necho '{\"diagnostics\": [], \"number_of_files\": 1}'";
    let output = run_stubbed_batch(held, &["."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("held its stdout open"), "{stderr}");
    let elapsed = started.elapsed();
    assert!(elapsed < std::time::Duration::from_secs(30), "{elapsed:?}");
}

// oxlint fails with terminal sequences on stderr.
// The refusal quotes them escaped.
#[cfg(unix)]
#[test]
fn a_tool_error_prints_its_hidden_characters_escaped() {
    let crash = "printf '\\033[2Jboom\\342\\200\\256' >&2\nexit 3";
    let output = run_stubbed_batch(crash, &["."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("\\u{1b}[2Jboom\\u{202e}"), "{stderr}");
    assert!(!stderr.contains(['\u{1b}', '\u{202e}']), "{stderr}");
}

// oxlint's child holds stdout, and no `kill` is on PATH.
// comply kills that child all the same.
#[cfg(unix)]
#[test]
fn a_held_stream_is_killed_without_a_kill_tool() {
    let marks = TempDir::new().unwrap();
    let pid_file = marks.path().join("sleep.pid");
    let held = format!(
        "/bin/sleep 40 &\necho $! > '{}'\n\
         echo '{{\"diagnostics\": [], \"number_of_files\": 1}}'",
        pid_file.display()
    );
    let output = run_stubbed_batch_with(&held, &["."], Vec::new());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("held its stdout open"), "{stderr}");
    let pid = written(&pid_file, std::time::Duration::from_secs(5));
    assert!(!pid.is_empty(), "the stub never started sleep");
    let wait = std::time::Duration::from_secs(5);
    assert!(!outlives(&pid, wait), "sleep outlived comply");
}

// `.eslintignore` drops `gen.ts` and `out/` from a full scan.
// A git file scope drops them too, alone or not.
#[test]
fn a_git_scope_drops_the_files_eslintignore_drops() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let flawed = "var x = 1;\ndebugger;\nexport { x };\n";
    fs::create_dir_all(root.join("out")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("package.json"),
        "{\"name\":\"fx\",\"private\":true}\n",
    )
    .unwrap();
    fs::write(root.join(".eslintignore"), "gen.ts\nout/\n").unwrap();
    fs::write(root.join("tsconfig.json"), "{}\n").unwrap();
    fs::write(root.join("gen.ts"), flawed).unwrap();
    common::without_type_aware_rules(root);
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
    let scan = |args: &[&str]| {
        let output = common::comply()
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.code(), stdout, stderr)
    };
    let (code, stdout, stderr) = scan(&["--staged"]);
    assert_eq!(code, Some(0), "alone: {stdout}{stderr}");

    fs::write(root.join("out/y.ts"), flawed).unwrap();
    fs::write(root.join("src/a.ts"), "export const A = 1;\n").unwrap();
    git(root, &["add", "-A"]);
    for args in [&["--staged"][..], &["."][..]] {
        let (code, stdout, stderr) = scan(args);
        assert_eq!(code, Some(0), "{args:?}: {stdout}{stderr}");
    }
}

/// A misused promise: tsgolint's `no-misused-promises` flags line 6.
const MISUSED_PROMISE: &str = "export async function load(): Promise<number> {
  return 2;
}

export function check(): boolean {
  if (load()) {
    return true;
  }
  return false;
}
";

/// A repo of two TypeScript packages, `pkg-a` and `pkg-b`, committed.
/// The sidecar rules are off; tsgolint still runs.
fn two_package_repo(root: &std::path::Path) {
    for package in ["pkg-a", "pkg-b"] {
        let dir = root.join(package);
        fs::create_dir_all(&dir).unwrap();
        let manifest = format!("{{\"name\":\"{package}\",\"private\":true}}\n");
        fs::write(dir.join("package.json"), manifest).unwrap();
        let tsconfig = "{\"compilerOptions\":{\"strict\":true}}\n";
        fs::write(dir.join("tsconfig.json"), tsconfig).unwrap();
    }
    fs::write(root.join("pkg-a/a.ts"), "export const A = 1;\n").unwrap();
    fs::write(root.join("pkg-b/base.ts"), "export const B = 1;\n").unwrap();
    common::without_type_aware_rules(root);
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "user.name", "test"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "base"]);
}

/// The code, stdout and stderr of `comply --staged` in `root`.
fn staged_scan(root: &std::path::Path) -> (Option<i32>, String, String) {
    let output = common::comply()
        .current_dir(root)
        .arg("--staged")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code(), stdout, stderr)
}

// oxlint names each file as passed, relative to the scan.
// A partial scan must still keep its type-aware findings.
#[test]
fn a_staged_scan_keeps_the_type_aware_findings() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    two_package_repo(root);
    fs::write(root.join("pkg-b/b.ts"), MISUSED_PROMISE).unwrap();
    git(root, &["add", "pkg-b/b.ts"]);
    let (code, stdout, stderr) = staged_scan(root);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let finding = "pkg-b/b.ts:6:7: error [no-misused-promises]";
    assert!(stdout.contains(finding), "{stdout}{stderr}");
}

// 900 long paths pass ARG_MAX (2 MiB) in one call.
// Batches keep it under, and the finding stays.
// Under 1,000 files, the engine has no time budget.
#[test]
fn a_change_past_the_batch_bound_is_split() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    two_package_repo(root);
    let name = "y".repeat(200);
    let deep = vec!["z".repeat(250); 9].join("/");
    for group in 0..6 {
        let sub = root
            .join("pkg-b")
            .join(format!("{group}{}", "x".repeat(249)))
            .join(&deep);
        fs::create_dir_all(&sub).unwrap();
        for index in 0..150 {
            let source = format!("export const V{index} = {group};\n");
            fs::write(sub.join(format!("{index}{name}.ts")), source).unwrap();
        }
    }
    fs::write(root.join("pkg-b/b.ts"), MISUSED_PROMISE).unwrap();
    git(root, &["add", "-A"]);
    let (code, stdout, stderr) = staged_scan(root);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let finding = "pkg-b/b.ts:6:7: error [no-misused-promises]";
    assert!(stdout.contains(finding), "{stdout}{stderr}");
}

// `pkg-a` sorts first; `pkg-b` is still type-checked.
#[test]
fn a_staged_scan_type_checks_every_changed_package() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    two_package_repo(root);
    fs::write(root.join("pkg-a/a.ts"), "export const A = 2;\n").unwrap();
    fs::write(root.join("pkg-b/b.ts"), MISUSED_PROMISE).unwrap();
    git(root, &["add", "-A"]);
    let (code, stdout, stderr) = staged_scan(root);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let finding = "pkg-b/b.ts:6:7: error [no-misused-promises]";
    assert!(stdout.contains(finding), "{stdout}{stderr}");
}

// The walk prunes these directories.
// A git scope still lists the file.
// tsgolint gets it all the same.
#[test]
fn a_staged_file_the_walk_prunes_is_type_checked() {
    for pruned in ["vendor", "build", ".cache"] {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        two_package_repo(root);
        let file = format!("pkg-b/{pruned}/v.ts");
        fs::create_dir_all(root.join("pkg-b").join(pruned)).unwrap();
        fs::write(root.join(&file), MISUSED_PROMISE).unwrap();
        git(root, &["add", "-f", &file]);
        let (code, stdout, stderr) = staged_scan(root);
        assert_eq!(code, Some(1), "{pruned}: {stdout}{stderr}");
        let finding = format!("{file}:6:7: error [no-misused-promises]");
        assert!(stdout.contains(&finding), "{pruned}: {stdout}{stderr}");
    }
}

/// An unchanged module: `load` returns a promise.
const PROMISE_MODULE: &str = "export async function load(): Promise<number> {
  return 2;
}
";

/// A misuse of `load` that only its type reveals.
const IMPORTED_MISUSE: &str = "import { load } from \"./loader\";

export function check(): boolean {
  if (load()) {
    return true;
  }
  return false;
}
";

// Only the changed file goes to tsgolint.
// Its import still brings the types, with or without tsconfig.
#[test]
fn a_staged_file_keeps_the_types_of_an_unchanged_import() {
    for has_tsconfig in [true, false] {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        two_package_repo(root);
        if !has_tsconfig {
            fs::remove_file(root.join("pkg-b/tsconfig.json")).unwrap();
        }
        fs::write(root.join("pkg-b/loader.ts"), PROMISE_MODULE).unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", "loader"]);
        fs::write(root.join("pkg-b/b.ts"), IMPORTED_MISUSE).unwrap();
        git(root, &["add", "pkg-b/b.ts"]);
        let (code, stdout, stderr) = staged_scan(root);
        assert_eq!(code, Some(1), "{has_tsconfig}: {stdout}{stderr}");
        let finding = "pkg-b/b.ts:4:7: error [no-misused-promises]";
        assert!(stdout.contains(finding), "{has_tsconfig}: {stdout}{stderr}");
        // Without the module, nothing reveals the misuse.
        git(root, &["rm", "-q", "pkg-b/loader.ts"]);
        let (_, stdout, _) = staged_scan(root);
        assert!(
            !stdout.contains("[no-misused-promises]"),
            "{has_tsconfig}: {stdout}"
        );
    }
}

// A partial scan judges only its changed files.
// tsgolint gets those, not the rest of their package.
#[cfg(unix)]
#[test]
fn a_staged_scan_passes_tsgolint_only_its_changed_files() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    two_package_repo(root);
    fs::write(root.join("pkg-b/b.ts"), MISUSED_PROMISE).unwrap();
    git(root, &["add", "pkg-b/b.ts"]);
    // Each type-aware call writes its files to $ARGS_LOG.
    let record = "is_file=0; count=0\n\
                  for arg in \"$@\"; do\n\
                  if [ $is_file = 1 ]; then count=$((count + 1)); case \"$*\" in \
                  *--type-aware*) echo \"$arg\" >> \"$ARGS_LOG\";; esac; fi\n\
                  if [ \"$arg\" = -- ]; then is_file=1; fi\n\
                  done\n\
                  echo \"{\\\"diagnostics\\\": [], \\\"number_of_files\\\": $count}\"";
    // comply clears the stub's environment, so it sets $ARGS_LOG.
    let logs = TempDir::new().unwrap();
    let log = logs.path().join("type-aware-files.txt");
    let bin = stub_oxlint(&format!("ARGS_LOG='{}'\n{record}", log.display()));
    let output = common::comply()
        .current_dir(root)
        .env("COMPLY_TEST_NODE", bin.path().join("node"))
        .arg("--staged")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let passed = fs::read_to_string(&log).unwrap_or_default();
    let files: Vec<&str> = passed.lines().collect();
    assert_eq!(files.len(), 1, "{passed}{stderr}");
    assert!(files[0].ends_with("pkg-b/b.ts"), "{passed}{stderr}");
}

// oxlint 1.90.0 names plugins `typescript(…)`, `import(…)`, `jest(…)`.
// Each finding still carries its comply rule id.
#[cfg(unix)]
#[test]
fn oxlint_190_findings_carry_the_comply_rule_id() {
    let out = oxlint_190_run(&["."], "");
    for finding in [
        "src/app.ts:6:3: error [no-floating-promises]",
        "src/app.ts:20:20: error [typescript/array-type]",
        "src/state.ts:1:8: error [import/no-mutable-exports]",
        "src/state.ts:4:10: error [unicorn/no-array-for-each]",
        "src/state.ts:11:23: error [promise/param-names]",
        "src/view.tsx:5:17: error [react-exhaustive-deps]",
        "src/view.tsx:7:26: error [react-jsx-curly-brace-presence]",
        "src/app.test.ts:3:14: error [jest-no-export]",
    ] {
        assert!(out.contains(finding), "{finding} missing:\n{out}");
    }
    // No finding keeps the `plugin(rule)` code oxlint wrote.
    for line in out.lines() {
        let id = line
            .split_once(" [")
            .and_then(|(_, rest)| rest.split_once(']'));
        assert!(!id.is_some_and(|(id, _)| id.contains('(')), "{line}");
    }
}

// Each rule filter reads the comply rule id.
// Tests may await plain values.
// Pass-through arrows need no `async`.
// jest rules check `.test.` and `.spec.` files.
// `it` alone is consistent.
#[cfg(unix)]
#[test]
fn oxlint_190_findings_go_through_the_rule_filters() {
    let out = oxlint_190_run(&["."], "");
    for kept in [
        "src/app.ts:11:16: error [await-thenable]",
        "src/app.ts:14:1: error [promise-function-async]",
        "src/app.test.ts:3:14: error [jest-no-export]",
    ] {
        assert!(out.contains(kept), "{kept} missing:\n{out}");
    }
    // A dropped finding shows under no code, old or new.
    for (place, rule) in [
        ("src/app.test.ts:7:9:", "await-thenable"),
        ("src/app.ts:21:22:", "promise-function-async"),
        ("src/tx-test.ts:1:14:", "no-export"),
        ("src/app.test.ts:5:1:", "consistent-test-it"),
    ] {
        let shown = out
            .lines()
            .any(|line| line.contains(place) && line.contains(rule));
        assert!(!shown, "{place} {rule} kept:\n{out}");
    }
}

// comply.toml turns a delegated rule off by its comply id.
#[cfg(unix)]
#[test]
fn oxlint_190_findings_follow_comply_toml() {
    let toml = "[rules.return-await]\ndisabled = true\n\n\
                [overrides.\"src/view.tsx\"]\ndisable = [\"react-jsx-curly-brace-presence\"]\n";
    let out = oxlint_190_run(&["."], toml);
    for (finding, kept) in [
        ("src/app.ts:6:3: error [no-floating-promises]", true),
        ("src/app.ts:11:10: error [return-await]", false),
        (
            "src/view.tsx:7:26: error [react-jsx-curly-brace-presence]",
            false,
        ),
    ] {
        assert_eq!(out.contains(finding), kept, "{finding}:\n{out}");
    }
}

// `comply rules` keeps the findings of the rules it names.
#[cfg(unix)]
#[test]
fn oxlint_190_findings_answer_comply_rules() {
    let out = oxlint_190_run(&["rules", "no-floating-promises", "."], "");
    assert!(
        out.contains("src/app.ts:6:3: error [no-floating-promises]"),
        "{out}"
    );
}

/// `dir` as a repository with one commit of everything.
/// `target/` stays out of git, as in a real crate.
fn committed(dir: TempDir) -> TempDir {
    let root = dir.path();
    fs::write(root.join(".gitignore"), "target/\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    dir
}

/// A committed crate whose index changes `src/lib.rs`.
fn crate_with_a_staged_change() -> TempDir {
    let dir = committed(rust_crate(&[(
        "src/lib.rs",
        "//! Fixture.\n#![deny(missing_docs)]\n/// One.\npub const ONE: u8 = 1;\n",
    )]));
    let lib = dir.path().join("src/lib.rs");
    fs::write(
        lib,
        "//! Fixture.\n#![deny(missing_docs)]\n/// Two.\npub const TWO: u8 = 2;\n",
    )
    .unwrap();
    git(dir.path(), &["add", "src/lib.rs"]);
    dir
}

/// comply's exit code, stdout and stderr for `args` in `root`.
fn comply_in(root: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    let output = common::comply()
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .args(args)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code(), stdout, stderr)
}

/// comply refuses `args`, naming `path` and why it read it.
fn refuses_the_divergent(root: &std::path::Path, args: &[&str], path: &str, why: &str) {
    let (code, stdout, stderr) = comply_in(root, args);
    assert_eq!(code, Some(2), "{args:?}: {stdout}{stderr}");
    assert!(!stdout.contains("all clear"), "{args:?}: {stdout}");
    assert!(stderr.contains("differ from"), "{args:?}: {stderr}");
    assert!(
        stderr.contains(&format!("\n  {path}\n")),
        "{args:?}: {stderr}"
    );
    assert!(stderr.contains(why), "{args:?}: {stderr}");
}

/// comply refuses `args`, naming the untracked `path` a tool reads.
fn refuses_the_untracked(root: &std::path::Path, args: &[&str], path: &str) {
    let (code, stdout, stderr) = comply_in(root, args);
    assert_eq!(code, Some(2), "{args:?}: {stdout}{stderr}");
    assert!(!stdout.contains("all clear"), "{args:?}: {stdout}");
    assert!(
        stderr.contains(&format!("\n  {path}\n")),
        "{args:?}: {stderr}"
    );
    assert!(
        stderr.contains("git does not track it"),
        "{args:?}: {stderr}"
    );
    // `generated` vouches for tsconfigs only. The remedy omits it.
    assert!(!stderr.contains("generated"), "{args:?}: {stderr}");
}

/// A nested ternary, which `no-nested-ternary` reports.
const NESTED_TERNARY: &str = "export const two = a ? b ? 1 : 2 : 3;\n";

/// Why comply reads a config or exclusion file.
const TO_DECIDE: &str = "to decide what it lints";

/// Why comply reads a file its cross-file rules walk.
const ACROSS_FILES: &str = "for its cross-file rules";

// An untracked `.complyignore` drops the staged ternary.
// Staged with it, it is refused; committed alone, it decides.
#[test]
fn an_untracked_complyignore_is_refused() {
    let dir = TempDir::new().unwrap();
    common::without_type_aware_rules(dir.path());
    let dir = committed(dir);
    let root = dir.path();
    fs::write(root.join("bad.ts"), NESTED_TERNARY).unwrap();
    git(root, &["add", "bad.ts"]);
    fs::write(root.join(".complyignore"), "bad.ts\n").unwrap();
    refuses_the_divergent(root, &["--staged"], ".complyignore", TO_DECIDE);
    git(root, &["add", ".complyignore"]);
    let (code, stdout, stderr) = comply_in(root, &["--staged"]);
    assert_eq!(code, Some(2), "{stdout}{stderr}");
    assert!(
        stderr.contains("commit the config change alone"),
        "{stderr}"
    );
    git(root, &["commit", "-qm", "ignore", "--", ".complyignore"]);
    let (code, stdout, stderr) = comply_in(root, &["--staged"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("differ from"), "{stderr}");
}

// The working-tree comply.toml turns the ternary's rule off.
// Set aside as told, the staged ternary is reported.
#[test]
fn an_unstaged_comply_toml_is_refused() {
    let dir = TempDir::new().unwrap();
    common::without_type_aware_rules(dir.path());
    let dir = committed(dir);
    let root = dir.path();
    fs::write(root.join("bad.ts"), NESTED_TERNARY).unwrap();
    git(root, &["add", "bad.ts"]);
    let off = "[rules.no-nested-ternary]\ndisabled = true\n";
    common::config_without_type_aware_rules(root, off);
    refuses_the_divergent(root, &["--staged"], "comply.toml", TO_DECIDE);
    let aside = ["stash", "push", "-q", "--keep-index", "--include-untracked"];
    git(root, &aside);
    let (code, stdout, stderr) = comply_in(root, &["--staged"]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("bad.ts:1:"), "{stdout}");
    assert!(stdout.contains("no-nested-ternary"), "{stdout}");
}

// clippy reads an untracked clippy.toml for its thresholds.
#[test]
fn an_untracked_clippy_toml_is_refused() {
    let dir = crate_with_a_staged_change();
    let root = dir.path();
    fs::write(root.join("clippy.toml"), "too-many-lines-threshold = 400\n").unwrap();
    refuses_the_untracked(root, &["--staged"], "clippy.toml");
}

// cargo reads an untracked `.cargo/config.toml` for its flags.
#[test]
fn an_untracked_cargo_config_is_refused() {
    let dir = crate_with_a_staged_change();
    let root = dir.path();
    fs::create_dir(root.join(".cargo")).unwrap();
    let config = "[build]\nrustflags = [\"--cfg\", \"fixture\"]\n";
    fs::write(root.join(".cargo/config.toml"), config).unwrap();
    refuses_the_untracked(root, &["--staged"], ".cargo/config.toml");
}

// The staged `src/lib.rs` declares the untracked `src/m.rs`.
// The staged run reads the index, but cargo compiles it.
// The walk of the crate reads it for a commit.
#[test]
fn an_untracked_module_beside_a_judged_file_is_refused() {
    let dir = crate_with_a_staged_change();
    let root = dir.path();
    let lib =
        "//! Fixture.\n#![deny(missing_docs)]\nmod m;\n/// Two.\npub const TWO: u8 = m::ONE;\n";
    fs::write(root.join("src/lib.rs"), lib).unwrap();
    git(root, &["add", "src/lib.rs"]);
    fs::write(root.join("src/m.rs"), "/// One.\npub const ONE: u8 = 1;\n").unwrap();
    refuses_the_divergent(root, &["--staged"], "src/m.rs", "had cargo compile them");
    git(root, &["commit", "-qm", "m"]);
    refuses_the_divergent(root, &["--last-commit"], "src/m.rs", ACROSS_FILES);
}

// The walk skips `build/`; only cargo's dep-info names the module.
// Once committed, the same scope is judged as usual.
#[test]
fn an_untracked_module_only_cargo_reads_is_refused() {
    let dir = crate_with_a_staged_change();
    let root = dir.path();
    let lib = "//! Fixture.\n#![deny(missing_docs)]\n#[path = \"../build/gen.rs\"]\nmod generated;\n\
               /// Two.\npub const TWO: u8 = generated::ONE;\n";
    fs::write(root.join("src/lib.rs"), lib).unwrap();
    git(root, &["add", "src/lib.rs"]);
    fs::create_dir(root.join("build")).unwrap();
    fs::write(
        root.join("build/gen.rs"),
        "/// One.\npub const ONE: u8 = 1;\n",
    )
    .unwrap();
    let compiled = "had cargo compile them";
    refuses_the_divergent(root, &["--staged"], "build/gen.rs", compiled);
    git(root, &["commit", "-qm", "gen"]);
    refuses_the_divergent(root, &["--last-commit"], "build/gen.rs", compiled);
    git(root, &["add", "build/gen.rs"]);
    git(root, &["commit", "-q", "--amend", "--no-edit"]);
    let (code, stdout, stderr) = comply_in(root, &["--last-commit"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("differ from"), "{stderr}");
}

// `cargo clippy --fix` rewrites the whole crate.
// A staged run refuses `--fix`; the module stays as is.
#[test]
fn a_staged_fix_leaves_an_unstaged_module_as_is() {
    let lib =
        "//! Fixture.\n#![deny(missing_docs)]\npub mod m;\n/// One.\npub const ONE: u8 = 1;\n";
    let clean = "//! M.\n/// Empty.\npub fn none(v: &[u8]) -> bool {\n    v.is_empty()\n}\n";
    let dir = committed(rust_crate(&[("src/lib.rs", lib), ("src/m.rs", clean)]));
    let root = dir.path();
    fs::write(root.join("src/lib.rs"), lib.replace("u8 = 1", "u8 = 2")).unwrap();
    git(root, &["add", "src/lib.rs"]);
    let unstaged = clean.replace("v.is_empty()", "v.len() == 0");
    fs::write(root.join("src/m.rs"), &unstaged).unwrap();
    let (code, stdout, stderr) = comply_in(root, &["--staged", "--fix"]);
    assert_eq!(code, Some(2), "{stdout}{stderr}");
    assert!(stderr.contains("--staged judges the index"), "{stderr}");
    assert_eq!(fs::read_to_string(root.join("src/m.rs")).unwrap(), unstaged);
}

// comply never enters `.tool/`, nor reads `scratch/` for a query.
// Their untracked configs leave the staged query judged.
#[test]
fn a_decision_file_comply_never_reads_does_not_refuse_staged() {
    let dir = committed(TempDir::new().unwrap());
    let root = dir.path();
    fs::create_dir(root.join(".tool")).unwrap();
    fs::write(root.join(".tool/.gitignore"), "cache\n").unwrap();
    fs::create_dir(root.join("scratch")).unwrap();
    fs::write(root.join("scratch/package.json"), "{}\n").unwrap();
    fs::write(root.join("q.sql"), SELECT_STAR).unwrap();
    git(root, &["add", "q.sql"]);
    let (code, stdout, stderr) = comply_in(root, &["--staged"]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("[sql-no-select-star]"), "{stdout}");
}

// The crate's walk enters `examples/`.
// No staged file sits beside its untracked `.gitignore`.
// The run then passes.
#[test]
fn an_untracked_gitignore_the_staged_walk_skips_passes() {
    let dir = crate_with_a_staged_change();
    let root = dir.path();
    fs::create_dir(root.join("examples")).unwrap();
    fs::write(root.join("examples/.gitignore"), "*.rs\n").unwrap();
    let (code, stdout, stderr) = comply_in(root, &["--staged"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stderr.contains("differ from"), "{stderr}");
}

// The crate's walk enters `examples/`.
// An untracked `.gitignore` beside a staged file is refused.
#[test]
fn an_untracked_gitignore_beside_a_staged_example_is_refused() {
    let dir = crate_with_a_staged_change();
    let root = dir.path();
    fs::create_dir(root.join("examples")).unwrap();
    fs::write(root.join("examples/q.sql"), SELECT_STAR).unwrap();
    git(root, &["add", "examples/q.sql"]);
    fs::write(root.join("examples/.gitignore"), "*.sql\n").unwrap();
    let (code, stdout, stderr) = comply_in(root, &["--staged"]);
    let out = format!("{stdout}{stderr}");
    assert_eq!(code, Some(2), "{out}");
    assert!(out.contains("git does not track them"), "{out}");
    assert!(out.contains("\n  examples/.gitignore\n"), "{out}");
}

// `pkg/comply.toml` mutes the rule for `pkg/` only.
// A run applies one comply.toml: a mixed scope is refused.
#[test]
fn a_file_under_another_comply_toml_is_refused() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("pkg/sub")).unwrap();
    let muted = "[rules.sql-no-select-star]\ndisabled = true\n";
    fs::write(dir.path().join("pkg/comply.toml"), muted).unwrap();
    let dir = committed(dir);
    let root = dir.path();
    for query in ["a.sql", "pkg/q.sql", "pkg/sub/r.sql"] {
        fs::write(root.join(query), SELECT_STAR).unwrap();
    }
    git(root, &["add", "-A"]);
    let (code, stdout, stderr) = comply_in(root, &["--staged"]);
    assert_eq!(code, Some(2), "{stdout}{stderr}");
    let named = "\n  pkg/q.sql\n  pkg/sub/r.sql\nthey fall under pkg/comply.toml";
    assert!(stderr.contains(named), "{stderr}");
    assert!(stderr.contains("Run comply from pkg for them"), "{stderr}");
    assert!(!stderr.contains("\n  a.sql"), "{stderr}");
    // From pkg, its own config judges its files.
    // The defaults never apply to them.
    // The root query is in the commit, under another config.
    let (code, stdout, stderr) = comply_in(&root.join("pkg"), &["--staged"]);
    assert_eq!(code, Some(2), "{stdout}{stderr}");
    let foreign =
        "\n  ../a.sql\nthey fall under no comply.toml, but this run applied pkg/comply.toml";
    assert!(stderr.contains(foreign), "{stderr}");
    assert!(!stderr.contains("q.sql"), "{stderr}");
    git(root, &["reset", "-q", "--", "a.sql"]);
    let (code, stdout, stderr) = comply_in(&root.join("pkg"), &["--staged"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    // From below it, the run misses it, and refuses.
    let (code, stdout, stderr) = comply_in(&root.join("pkg/sub"), &["--staged"]);
    assert_eq!(code, Some(2), "{stdout}{stderr}");
    let applied = "this run applied comply's defaults";
    assert!(stderr.contains(applied), "{stderr}");
}

// The git child holds stdout open after git exits.
// comply names a toolchain gap, not a crash.
// git is there, so no install hint shows.
#[cfg(unix)]
#[test]
fn a_git_whose_child_holds_stdout_is_a_toolchain_gap() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let bin = TempDir::new().unwrap();
    let git_script = bin.path().join("git");
    fs::write(&git_script, "#!/bin/sh\nsleep 30 &\nexit 0\n").unwrap();
    fs::set_permissions(&git_script, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs = vec![bin.path().to_path_buf()];
    dirs.extend(std::env::split_paths(&path));
    let output = common::comply()
        .current_dir(dir.path())
        .env("PATH", std::env::join_paths(dirs).unwrap())
        .arg("--staged")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("held its stdout open"), "{stderr}");
    assert!(!stderr.contains("crashed unexpectedly"), "{stderr}");
    assert!(!stderr.contains("is git installed"), "{stderr}");
}

// Without git, comply cannot tell where a repository starts.
// It refuses, rather than search for configs above it.
// An absolute path makes the search climb.
#[cfg(unix)]
#[test]
fn a_root_check_without_git_refuses_the_run() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".git")).unwrap();
    let config_map = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: c\n";
    fs::write(root.join("cm.yaml"), config_map).unwrap();
    let empty = TempDir::new().unwrap();
    let output = common::comply()
        .current_dir(root)
        .env("PATH", empty.path())
        .arg(root.join("cm.yaml"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("where a repository starts"), "{stderr}");
}

/// A lib clippy finds clean.
const CLEAN_LIB: &str = "//! F.\n/// F.\npub fn f(v: &[u8]) -> bool {\n    v.is_empty()\n}\n";
/// The same lib, with one `clippy::len_zero`.
const LEN_ZERO_LIB: &str = "//! F.\n/// F.\npub fn f(v: &[u8]) -> bool {\n    v.len() == 0\n}\n";

/// comply on `root`, with cargo's target in `target`.
fn sharing(root: &std::path::Path, target: &std::path::Path) -> assert_cmd::Command {
    let mut command = common::comply();
    command
        .current_dir(root)
        .env("CARGO_TARGET_DIR", target)
        .arg(".");
    command
}

/// How many len_zero findings `command` reports, and its output.
fn len_zero_found(mut command: assert_cmd::Command) -> (usize, String) {
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let found = stdout
        .lines()
        .filter(|line| line.contains("clippy::len_zero") && line.contains("lib.rs"))
        .count();
    (found, format!("{stdout}{stderr}"))
}

/// Dates `root`'s sources from 2020, before any build.
fn backdate(root: &std::path::Path) {
    let old = std::time::UNIX_EPOCH
        .checked_add(std::time::Duration::from_secs(1_577_836_800))
        .unwrap();
    for file in ["Cargo.toml", "src/lib.rs"] {
        let file = fs::File::options()
            .write(true)
            .open(root.join(file))
            .unwrap();
        file.set_modified(old).unwrap();
    }
}

/// When each `fixture` unit file in `target` was written.
fn unit_times(
    target: &std::path::Path,
) -> std::collections::BTreeMap<std::path::PathBuf, std::time::SystemTime> {
    let mut times = std::collections::BTreeMap::new();
    let mut pending = vec![target.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let metadata = fs::metadata(&path).unwrap();
            if metadata.is_dir() {
                pending.push(path);
            } else if path.to_string_lossy().contains("fixture") {
                times.insert(path, metadata.modified().unwrap());
            }
        }
    }
    times
}

// Two copies share a cargo target outside both.
// Their members land in the same units.
// The older copy is judged on its own sources.
#[test]
fn a_copy_sharing_a_target_is_judged_on_its_own_sources() {
    let target = TempDir::new().unwrap();
    let clean = rust_crate(&[("src/lib.rs", CLEAN_LIB)]);
    let dirty = rust_crate(&[("src/lib.rs", LEN_ZERO_LIB)]);
    backdate(dirty.path());
    let (found, output) = len_zero_found(sharing(clean.path(), target.path()));
    assert_eq!(found, 0, "{output}");
    let (found, output) = len_zero_found(sharing(dirty.path(), target.path()));
    assert_eq!(found, 1, "{output}");
    assert!(output.contains("rebuilt"), "{output}");
}

/// The real cargo-clippy, and comply's first clippy pass logged.
#[cfg(unix)]
struct LoggedPass {
    real: std::path::PathBuf,
    log: std::path::PathBuf,
    /// A `CARGO_HOME` whose rustup names the logging toolchain.
    cargo_home: std::path::PathBuf,
}

/// A toolchain in `home` whose cargo-clippy logs comply's first pass.
/// comply asks the rustup of `CARGO_HOME` where its toolchain sits.
/// The rustup of `home` answers with this one.
#[cfg(unix)]
fn logging_cargo(home: &std::path::Path) -> LoggedPass {
    use std::os::unix::fs::PermissionsExt;
    let rustup = common::cargo_home().join("bin/rustup");
    let which = std::process::Command::new(&rustup)
        .args(["which", "cargo"])
        .output()
        .unwrap();
    let cargo = std::path::PathBuf::from(String::from_utf8(which.stdout).unwrap().trim());
    let real_bin = cargo.parent().unwrap();
    let real = real_bin.join("cargo-clippy");
    let log = home.join("log");
    let toolchain = home.join("toolchain");
    fs::create_dir_all(&toolchain).unwrap();
    cargo_home::with_tools(home, &["cargo-shear"]);
    let logging = format!(
        "if [ \"$1\" = clippy ] && [ \"$2\" != --version ] && [ ! -e '{log}' ]; then\n  \
         {{ printf '%s\\n' \"$CLIPPY_CONF_DIR\"; printf '%s\\n' \"$@\"; }} > '{log}'\nfi\n\
         exec '{real}' \"$@\"",
        log = log.display(),
        real = real.display()
    );
    let scripts = [
        (
            home.join("bin/rustup"),
            format!(
                "if [ \"$1\" = which ]; then echo '{}'; exit 0; fi\nexec '{}' \"$@\"",
                toolchain.join("cargo").display(),
                rustup.display()
            ),
        ),
        (
            toolchain.join("cargo"),
            format!("exec '{}' \"$@\"", cargo.display()),
        ),
        (
            toolchain.join("rustc"),
            format!("exec '{}' \"$@\"", real_bin.join("rustc").display()),
        ),
        (toolchain.join("cargo-clippy"), logging),
    ];
    for (script, body) in scripts {
        fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let cargo_home = home.to_path_buf();
    LoggedPass {
        real,
        log,
        cargo_home,
    }
}

/// `pass`, replayed by hand from `copy`, outside comply.
#[cfg(unix)]
fn replay(pass: &LoggedPass, copy: &std::path::Path, target: &std::path::Path) {
    let logged = fs::read_to_string(&pass.log).unwrap();
    let mut lines = logged.lines();
    let conf = lines.next().unwrap();
    let mut args: Vec<String> = lines.map(str::to_owned).collect();
    let at = args
        .iter()
        .position(|arg| arg == "--manifest-path")
        .unwrap();
    let manifest = args.get_mut(at.saturating_add(1)).unwrap();
    *manifest = copy.join("Cargo.toml").display().to_string();
    let status = std::process::Command::new(&pass.real)
        .args(&args)
        .current_dir(copy)
        .env("CARGO_TARGET_DIR", target)
        .env("CLIPPY_CONF_DIR", conf)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_BUILD_RUSTFLAGS")
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
}

// Outside comply, cargo rebuilt the unit from the other copy.
// comply does not replay that copy's findings.
#[cfg(unix)]
#[test]
fn a_unit_the_other_copy_rebuilt_outside_comply_is_rebuilt() {
    let target = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let pass = logging_cargo(home.path());
    let clean = rust_crate(&[("src/lib.rs", CLEAN_LIB)]);
    let mut logged = sharing(clean.path(), target.path());
    logged.env("CARGO_HOME", &pass.cargo_home);
    let (found, output) = len_zero_found(logged);
    assert_eq!(found, 0, "{output}");
    let dirty = rust_crate(&[("src/lib.rs", LEN_ZERO_LIB)]);
    replay(&pass, dirty.path(), target.path());
    let (found, output) = len_zero_found(sharing(clean.path(), target.path()));
    assert_eq!(found, 0, "{output}");
    assert!(output.contains("rebuilt"), "{output}");
}

// The other copy rebuilt the unit from its own sources.
// A restored cache gave the unit its old date back.
#[cfg(unix)]
#[test]
fn a_unit_rebuilt_from_other_sources_under_its_old_date_is_rebuilt() {
    let target = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let pass = logging_cargo(home.path());
    let clean = rust_crate(&[("src/lib.rs", CLEAN_LIB)]);
    let mut logged = sharing(clean.path(), target.path());
    logged.env("CARGO_HOME", &pass.cargo_home);
    let (found, output) = len_zero_found(logged);
    assert_eq!(found, 0, "{output}");
    let built = unit_times(target.path());
    let dirty = rust_crate(&[("src/lib.rs", LEN_ZERO_LIB)]);
    replay(&pass, dirty.path(), target.path());
    for (unit, dated) in &built {
        let reopened = fs::File::options().write(true).open(unit);
        if let Ok(file) = reopened {
            file.set_modified(*dated).unwrap();
        }
    }
    let (found, output) = len_zero_found(sharing(clean.path(), target.path()));
    assert_eq!(found, 0, "{output}");
    assert!(output.contains("rebuilt"), "{output}");
}

// Judged code may write a record into the shared target.
// A copy of a valid record there is still ignored.
#[test]
fn a_record_forged_in_the_target_is_not_trusted() {
    let target = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let dirty = rust_crate(&[("src/lib.rs", LEN_ZERO_LIB)]);
    let run = || {
        let mut command = sharing(dirty.path(), target.path());
        command.env("XDG_CACHE_HOME", cache.path());
        command
    };
    let (found, output) = len_zero_found(run());
    assert_eq!(found, 1, "{output}");
    let records = cache.path().join("comply/units");
    let valid = fs::read_dir(&records)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    let forged = target.path().join("comply/units.json");
    fs::copy(valid.join("units.json"), &forged).unwrap();
    // From here, comply's cache is empty.
    fs::remove_dir_all(&records).unwrap();
    let (found, output) = len_zero_found(run());
    assert_eq!(found, 1, "{output}");
    assert!(output.contains("rebuilt"), "{output}");
}

// Without another copy, comply rebuilds nothing.
// An unreadable record rebuilds, and never vouches.
#[test]
fn a_lone_copy_rebuilds_nothing_until_its_record_is_unreadable() {
    let target = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let dirty = rust_crate(&[("src/lib.rs", LEN_ZERO_LIB)]);
    let run = || {
        let mut command = sharing(dirty.path(), target.path());
        command.env("XDG_CACHE_HOME", cache.path());
        command
    };
    let (found, output) = len_zero_found(run());
    assert_eq!(found, 1, "{output}");
    let built = unit_times(target.path());
    let (found, output) = len_zero_found(run());
    assert_eq!(found, 1, "{output}");
    assert!(!output.contains("rebuilt"), "{output}");
    assert_eq!(unit_times(target.path()), built);
    // The record lives in comply's cache, not the target.
    for record in fs::read_dir(cache.path().join("comply/units")).unwrap() {
        let dir = record.unwrap().path();
        if dir.is_dir() {
            fs::write(dir.join("units.json"), "{").unwrap();
        }
    }
    let (found, output) = len_zero_found(run());
    assert_eq!(found, 1, "{output}");
    assert!(output.contains("rebuilt"), "{output}");
}

/// Judges `copy`, then dirties it under its old date.
/// Cargo would replay the clean findings; comply rebuilds.
fn assert_judged_again_after_touch(copy: &std::path::Path, run: impl Fn() -> assert_cmd::Command) {
    let (found, output) = len_zero_found(run());
    assert_eq!(found, 0, "{output}");
    let lib = copy.join("src/lib.rs");
    let dated = fs::metadata(&lib).unwrap().modified().unwrap();
    fs::write(&lib, LEN_ZERO_LIB).unwrap();
    fs::File::options()
        .write(true)
        .open(&lib)
        .and_then(|file| file.set_modified(dated))
        .unwrap();
    let (found, output) = len_zero_found(run());
    assert_eq!(found, 1, "{output}");
    assert!(output.contains("rebuilt"), "{output}");
}

// A source edited, then dated back with `touch -d`.
#[test]
fn a_source_changed_under_its_old_date_is_judged_again() {
    let target = TempDir::new().unwrap();
    let copy = rust_crate(&[("src/lib.rs", CLEAN_LIB)]);
    assert_judged_again_after_touch(copy.path(), || sharing(copy.path(), target.path()));
}

// The same edit, with `touch -r`, in the default `target/`.
#[test]
fn a_source_changed_under_its_old_date_is_judged_again_in_its_own_target() {
    let copy = rust_crate(&[("src/lib.rs", CLEAN_LIB)]);
    assert_judged_again_after_touch(copy.path(), || {
        let mut command = common::comply();
        command.current_dir(copy.path()).arg(".");
        command
    });
}

// The commit guard judges each commit in a fresh copy.
// Cargo rebuilds its units itself; comply adds no rebuild.
#[test]
fn a_fresh_copy_sharing_the_target_adds_no_rebuild() {
    let target = TempDir::new().unwrap();
    let first = rust_crate(&[("src/lib.rs", LEN_ZERO_LIB)]);
    let (found, output) = len_zero_found(sharing(first.path(), target.path()));
    assert_eq!(found, 1, "{output}");
    let fresh = rust_crate(&[("src/lib.rs", LEN_ZERO_LIB)]);
    let (found, output) = len_zero_found(sharing(fresh.path(), target.path()));
    assert_eq!(found, 1, "{output}");
    assert!(!output.contains("rebuilt"), "{output}");
}

/// A Deployment naming its account, then a ConfigMap.
/// A document removed after them leaves the Deployment's untouched.
const WEB_DEPLOYMENT: &str = "apiVersion: apps/v1
kind: Deployment
metadata:
  name: web
spec:
  selector:
    matchLabels:
      app: web
  template:
    metadata:
      labels:
        app: web
    spec:
      serviceAccountName: sa
      containers:
        - name: web
          image: web:1.0
---
apiVersion: v1
kind: ConfigMap
metadata:
  name: c
";

/// Commits `before` as `all.yaml`, then stages `after`.
/// Returns the findings `--staged --diff-only` prints.
fn staged_manifest_findings(before: &str, after: &str) -> String {
    staged_findings(&[("all.yaml", before)], &[("all.yaml", after)], &[])
}

/// A repository holding the `files`, committed.
fn manifest_repository(files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    common::without_type_aware_rules(root);
    for (name, text) in files {
        fs::write(root.join(name), text).unwrap();
    }
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    dir
}

/// Commits the `before` files, stages `after`, removes `gone`.
/// Returns what `--staged --diff-only` prints, stdout first.
fn staged_findings(before: &[(&str, &str)], after: &[(&str, &str)], gone: &[&str]) -> String {
    let dir = manifest_repository(before);
    let root = dir.path();
    for (name, text) in after {
        fs::write(root.join(name), text).unwrap();
    }
    for name in gone {
        git(root, &["rm", "-q", name]);
    }
    git(root, &["add", "-A"]);
    let out = common::comply()
        .current_dir(root)
        .args(["--staged", "--diff-only"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    format!("{}{stderr}", String::from_utf8(out.stdout).unwrap())
}

/// Whether `output` names a finding in `file`.
fn flags_file(output: &str, file: &str) -> bool {
    output
        .lines()
        .any(|line| line.starts_with(&format!("{file}:")))
}

// The policy goes; the Deployment's document stays untouched.
#[test]
fn a_staged_removal_of_its_network_policy_keeps_the_deployment_finding() {
    let policy = "---\napiVersion: networking.k8s.io/v1\nkind: NetworkPolicy\nmetadata:\n  name: web\nspec:\n  podSelector:\n    matchLabels:\n      app: web\n";
    let stdout = staged_manifest_findings(&format!("{WEB_DEPLOYMENT}{policy}"), WEB_DEPLOYMENT);
    assert!(
        stdout.contains("all.yaml:1:1: error [k8s-require-network-policy]"),
        "{stdout}"
    );
}

// The index holds no policy; only the working copy does.
// A staged run reads the index, never the disk.
#[test]
fn a_staged_run_reads_linked_manifests_from_the_index() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    common::without_type_aware_rules(root);
    let unrelated = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: c\n";
    fs::write(root.join("netpol.yaml"), unrelated).unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    fs::write(root.join("deploy.yaml"), WEB_DEPLOYMENT).unwrap();
    git(root, &["add", "deploy.yaml"]);
    let policy = "apiVersion: networking.k8s.io/v1\nkind: NetworkPolicy\nmetadata:\n  name: web\nspec:\n  podSelector:\n    matchLabels:\n      app: web\n";
    fs::write(root.join("netpol.yaml"), policy).unwrap();
    let out = common::comply()
        .current_dir(root)
        .args(["--staged", "--diff-only"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("deploy.yaml:1:1: error [k8s-require-network-policy]"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// The account goes; the Deployment's document stays untouched.
#[test]
fn a_staged_removal_of_its_service_account_keeps_the_deployment_finding() {
    let account = "---\napiVersion: v1\nkind: ServiceAccount\nmetadata:\n  name: sa\n";
    let stdout = staged_manifest_findings(&format!("{WEB_DEPLOYMENT}{account}"), WEB_DEPLOYMENT);
    assert!(
        stdout.contains("all.yaml:14:7: error [k8s-non-existent-service-account]"),
        "{stdout}"
    );
}

/// A ConfigMap each manifest file keeps.
const OTHER_CONFIG_MAP: &str = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: other\n";

/// The NetworkPolicy selecting `app: web`.
const WEB_POLICY: &str = "apiVersion: networking.k8s.io/v1\nkind: NetworkPolicy\nmetadata:\n  name: web\nspec:\n  podSelector:\n    matchLabels:\n      app: web\n";

/// The account `WEB_DEPLOYMENT` names.
const WEB_ACCOUNT: &str = "apiVersion: v1\nkind: ServiceAccount\nmetadata:\n  name: sa\n";

/// The finding a missing `WEB_ACCOUNT` gives `deploy.yaml`.
const NO_ACCOUNT: &str = "deploy.yaml:14:7: error [k8s-non-existent-service-account]";

// The account leaves b.yaml; a.yaml stays unchanged.
#[test]
fn a_staged_removal_of_its_service_account_in_another_file_keeps_the_deployment_finding() {
    let stdout = staged_findings(
        &[
            ("a.yaml", WEB_DEPLOYMENT),
            ("b.yaml", &format!("{WEB_ACCOUNT}---\n{OTHER_CONFIG_MAP}")),
        ],
        &[("b.yaml", OTHER_CONFIG_MAP)],
        &[],
    );
    assert!(
        stdout.contains("a.yaml:14:7: error [k8s-non-existent-service-account]"),
        "{stdout}"
    );
}

// The account's file alone is deleted.
#[test]
fn a_staged_deletion_alone_reports_the_break_it_makes() {
    let stdout = staged_findings(
        &[("deploy.yaml", WEB_DEPLOYMENT), ("sa.yaml", WEB_ACCOUNT)],
        &[],
        &["sa.yaml"],
    );
    assert!(stdout.contains(NO_ACCOUNT), "{stdout}");
}

// The range ends with the account deleted.
#[test]
fn a_range_reports_the_break_its_end_makes() {
    let dir = manifest_repository(&[("deploy.yaml", WEB_DEPLOYMENT), ("sa.yaml", WEB_ACCOUNT)]);
    let root = dir.path();
    git(root, &["rm", "-q", "sa.yaml"]);
    git(root, &["commit", "-qm", "drop the account"]);
    let out = common::comply()
        .current_dir(root)
        .args(["--range", "HEAD~1", "HEAD", "--diff-only"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(NO_ACCOUNT), "{stdout}");
}

// The Deployment changes its labels; the committed policy selects nothing.
#[test]
fn a_staged_relabel_in_another_file_reports_the_dangling_policy() {
    let relabelled = WEB_DEPLOYMENT.replace("app: web", "app: api");
    let stdout = staged_findings(
        &[("deploy.yaml", WEB_DEPLOYMENT), ("netpol.yaml", WEB_POLICY)],
        &[("deploy.yaml", &relabelled)],
        &[],
    );
    let is_dangling = |line: &str| {
        line.starts_with("netpol.yaml:") && line.contains("[k8s-dangling-network-policy]")
    };
    assert!(stdout.lines().any(is_dangling), "{stdout}");
}

// The policy rule reads its own file only.
// So deploy.yaml was flagged before the policy left.
#[test]
fn a_policy_removed_from_another_file_leaves_the_in_file_debt_silent() {
    let stdout = staged_findings(
        &[
            ("deploy.yaml", WEB_DEPLOYMENT),
            (
                "netpol.yaml",
                &format!("{WEB_POLICY}---\n{OTHER_CONFIG_MAP}"),
            ),
        ],
        &[("netpol.yaml", OTHER_CONFIG_MAP)],
        &[],
    );
    assert!(!flags_file(&stdout, "deploy.yaml"), "{stdout}");
}

// Only Helm values change; no index fact moves.
#[test]
fn a_values_change_reports_no_linked_debt() {
    let stdout = staged_findings(
        &[
            ("deploy.yaml", WEB_DEPLOYMENT),
            ("values.yaml", "replicas: 1\n"),
        ],
        &[("values.yaml", "replicas: 2\n")],
        &[],
    );
    assert!(!flags_file(&stdout, "deploy.yaml"), "{stdout}");
}

// The budget in pdb.yaml is renamed.
// The budget rule reads its own file only.
#[test]
fn a_pre_existing_disruption_budget_debt_stays_silent() {
    let budget = "apiVersion: policy/v1\nkind: PodDisruptionBudget\nmetadata:\n  name: web\nspec:\n  minAvailable: 1\n  selector:\n    matchLabels:\n      app: web\n";
    let renamed = budget.replace("name: web", "name: web-budget");
    let stdout = staged_findings(
        &[("deploy.yaml", WEB_DEPLOYMENT), ("pdb.yaml", budget)],
        &[("pdb.yaml", &renamed)],
        &[],
    );
    assert!(!flags_file(&stdout, "deploy.yaml"), "{stdout}");
}

const NON_CANONICAL: &str = "k8s-non-canonical-manifest";

/// The files of `files` with a `rule` finding.
fn flagged_files(files: &[(&str, &str)], rule: &str) -> Vec<String> {
    let mut flagged: Vec<String> = findings(files, rule)
        .iter()
        .filter_map(|line| line.split(':').next())
        .map(str::to_owned)
        .collect();
    flagged.sort();
    flagged.dedup();
    flagged
}

// kubectl applies the merge: a privileged Deployment.
#[test]
fn a_merge_key_hiding_a_privileged_deployment_is_reported() {
    let at_top = "<<: {apiVersion: apps/v1, kind: Deployment}
metadata: {name: web, namespace: prod}
spec:
  selector: {matchLabels: {app: web}}
  template:
    metadata: {labels: {app: web}}
    spec: {containers: [{name: web, image: nginx, securityContext: {privileged: true}}]}
";
    let nested = "x-pod: &s
  containers: [{name: web, image: nginx, securityContext: {privileged: true}}]
apiVersion: apps/v1
kind: Deployment
metadata: {name: web, namespace: prod}
spec:
  selector: {matchLabels: {app: web}}
  template:
    metadata: {labels: {app: web}}
    spec: {<<: *s}
";
    let files = [("deploy/top.yaml", at_top), ("deploy/nested.yaml", nested)];
    assert_eq!(
        flagged_files(&files, NON_CANONICAL),
        ["deploy/nested.yaml", "deploy/top.yaml"]
    );
}

/// A host-network pod, its `apiVersion` key written `key`.
fn host_network_pod(key: &str) -> String {
    format!(
        "{key}: v1\nkind: Pod\nmetadata:\n  name: p\nspec:\n  hostNetwork: true\n  containers:\n    - name: a\n      image: a:1\n"
    )
}

// No substring search sees through the escape.
#[test]
fn a_manifest_whose_api_version_key_uses_an_escape_is_judged() {
    let escaped = "api\x5cu0056ersion";
    let yaml = host_network_pod(&format!("\"{escaped}\""));
    let json =
        r#"{"apiVersion":"v1","kind":"Pod","metadata":{"name":"p"},"spec":{"hostNetwork":true}}"#
            .replace("apiVersion", escaped);
    assert!(!yaml.contains("apiVersion") && !json.contains("apiVersion"));
    let files = [("pod.yaml", yaml.as_str()), ("pod.json", json.as_str())];
    assert_eq!(
        flagged_files(&files, "k8s-no-host-network"),
        ["pod.json", "pod.yaml"]
    );
}

// The alias stands for `apiVersion`; kubectl resolves it.
#[test]
fn a_manifest_whose_api_version_key_is_an_alias_is_reported() {
    let pod = "kind: Pod
metadata:
  name: p
  labels: {a: &k apiVersion}
*k : v1
spec:
  hostNetwork: true
";
    assert_eq!(
        flagged_files(&[("pod.yaml", pod)], NON_CANONICAL),
        ["pod.yaml"]
    );
}

// kubectl reads YAML 1.1: `yes`, `on` and `True` are true.
#[test]
fn yaml_1_1_booleans_read_as_kubectl_reads_them() {
    let pod = "apiVersion: v1
kind: Pod
metadata:
  name: p
spec:
  hostNetwork: yes
  hostPID: on
  hostIPC: maybe
  containers:
    - name: a
      image: a:1
      securityContext: {privileged: True, readOnlyRootFilesystem: True}
";
    let files = [("pod.yaml", pod)];
    for rule in [
        "k8s-no-host-network",
        "k8s-no-host-pid",
        "k8s-no-host-ipc",
        "k8s-no-privileged-container",
    ] {
        assert_eq!(flagged_files(&files, rule), ["pod.yaml"], "{rule}");
    }
    let unreadable = findings(&files, "k8s-no-host-ipc");
    assert!(
        unreadable
            .iter()
            .all(|line| line.contains("hostIPC is unreadable")),
        "{unreadable:?}"
    );
    assert_eq!(
        flagged_files(&files, "k8s-require-read-only-root"),
        Vec::<String>::new()
    );
}

// kubectl keeps the last value; rules read the first.
#[test]
fn a_repeated_key_in_a_manifest_is_reported() {
    let pod = "apiVersion: v1\nkind: Pod\nmetadata:\n  name: p\nspec:\n  hostIPC: false\n  hostIPC: true\n  containers:\n    - name: a\n      image: a:1\n";
    let files = [("pod.yaml", pod)];
    assert_eq!(flagged_files(&files, NON_CANONICAL), ["pod.yaml"]);
}

// The Deployment changes its labels; the policy selects nothing.
#[test]
fn a_staged_relabel_of_the_deployment_keeps_the_dangling_policy_finding() {
    let policy = "---\napiVersion: networking.k8s.io/v1\nkind: NetworkPolicy\nmetadata:\n  name: web\nspec:\n  podSelector:\n    matchLabels:\n      app: web\n  policyTypes: [Ingress]\n";
    let before = format!("{WEB_DEPLOYMENT}{policy}");
    let after = before
        .replace("app: web\n  template:", "app: api\n  template:")
        .replacen("labels:\n        app: web", "labels:\n        app: api", 1);
    assert_ne!(before, after);
    let stdout = staged_manifest_findings(&before, &after);
    assert!(stdout.contains("[k8s-dangling-network-policy]"), "{stdout}");
}

// Helm renders an unquoted template; the field is set.
// The empty and null copies show each rule still fires.
#[test]
fn an_unquoted_template_value_sets_its_field() {
    let templated = "apiVersion: apps/v1
kind: Deployment
metadata:
  name: web
  namespace: {{ .Release.Namespace }}
spec:
  strategy:
    rollingUpdate:
      maxUnavailable: {{ .Values.maxUnavailable }}
  selector:
    matchLabels:
      app: web
  template:
    metadata:
      labels:
        app: web
    spec:
      containers:
        - name: web
          image: web:1.0
          resources:
            requests:
              cpu: {{ .Values.cpu }}
              memory: {{ .Values.memory }}
            limits:
              cpu: {{ .Values.cpu }}
              memory: {{ .Values.memory }}
          securityContext:
            allowPrivilegeEscalation: {{ .Values.escalate }}
            runAsNonRoot: {{ .Values.nonRoot }}
            readOnlyRootFilesystem: {{ .Values.readOnlyRoot }}
          volumeMounts:
            - name: host
              mountPath: /host
              readOnly: {{ .Values.mountReadOnly }}
      volumes:
        - name: host
          hostPath:
            path: /var/log
";
    let templates = [
        "{{ .Release.Namespace }}",
        "{{ .Values.cpu }}",
        "{{ .Values.memory }}",
        "{{ .Values.maxUnavailable }}",
        "{{ .Values.escalate }}",
        "{{ .Values.nonRoot }}",
        "{{ .Values.readOnlyRoot }}",
        "{{ .Values.mountReadOnly }}",
    ];
    let unset = |value: &str| {
        templates
            .iter()
            .fold(templated.to_owned(), |text, template| {
                text.replace(template, value)
            })
    };
    let (empty, null) = (unset("''"), unset("~"));
    let files = [
        ("templated.yaml", templated),
        ("empty.yaml", empty.as_str()),
        ("null.yaml", null.as_str()),
    ];
    let rules = [
        "k8s-require-explicit-namespace",
        "k8s-require-resource-limits",
        "k8s-require-resource-requests",
        "k8s-rolling-update-zero-unavailable",
        "k8s-disallow-privilege-escalation",
        "k8s-require-run-as-non-root",
        "k8s-require-read-only-root",
        "k8s-no-writable-host-mount",
    ];
    for rule in rules {
        let flagged = flagged_files(&files, rule);
        assert_eq!(flagged, ["empty.yaml", "null.yaml"], "{rule}");
    }
}

// kubectl reads each of these as zero.
#[test]
fn a_zero_written_otherwise_is_zero_unavailable() {
    let deployment = |zero: &str| {
        format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\n  \
             namespace: prod\nspec:\n  strategy:\n    rollingUpdate:\n      \
             maxUnavailable: {zero}\n"
        )
    };
    let written = ["0%", "00", "0x0", "+0", "1"];
    let files: Vec<(String, String)> = written
        .iter()
        .enumerate()
        .map(|(at, zero)| (format!("d{at}.yaml"), deployment(zero)))
        .collect();
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    let flagged = flagged_files(&files, "k8s-rolling-update-zero-unavailable");
    assert_eq!(flagged, ["d4.yaml"]);
}

// kubectl applies each item of a List alone.
#[test]
fn a_list_item_is_judged_in_flow_style_and_in_json() {
    let flow = "apiVersion: v1\nkind: List\nmetadata:\n  namespace: prod\n\
                items: [{apiVersion: v1, kind: ConfigMap, metadata: {name: c}}]\n";
    let json = r#"{"apiVersion": "v1", "kind": "List", "items": [
  {"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "a", "namespace": "prod"}},
  {"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "b", "namespace": "prod"}}]}
"#;
    let files = [("flow.yaml", flow), ("list.json", json)];
    let found = findings(&files, "k8s-require-explicit-namespace");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].starts_with("flow.yaml:"), "{found:?}");
}

// JSON writes every mapping in flow style.
#[test]
fn json_manifests_read_their_selectors_and_data() {
    let deployment = r#"{"apiVersion": "apps/v1", "kind": "Deployment",
 "metadata": {"name": "web", "namespace": "prod"},
 "spec": {"selector": {"matchLabels": {"app": "web"}},
  "template": {"metadata": {"labels": {"app": "api"}},
   "spec": {"containers": [{"name": "web", "image": "web:1"}]}}}}
"#;
    let secret = r#"{"apiVersion": "v1", "kind": "Secret",
 "metadata": {"name": "s", "namespace": "prod"}, "data": {"password": "cGFzcw=="}}
"#;
    let config = r#"{"apiVersion": "v1", "kind": "ConfigMap",
 "metadata": {"name": "c", "namespace": "prod"}, "data": {"DB_PASSWORD": "x"}}
"#;
    let files = [
        ("deploy.json", deployment),
        ("secret.json", secret),
        ("cm.json", config),
    ];
    let expected = [
        ("k8s-mismatching-selector", "deploy.json"),
        ("k8s-no-plaintext-secret-in-git", "secret.json"),
        ("k8s-no-secrets-in-configmap", "cm.json"),
    ];
    for (rule, file) in expected {
        assert_eq!(flagged_files(&files, rule), [file], "{rule}");
    }
}

/// A pod in `default` running as `account`.
fn json_pod(account: &str) -> String {
    format!(
        "{{\"apiVersion\": \"v1\", \"kind\": \"Pod\", \"metadata\": {{\"name\": \"{account}\", \
         \"namespace\": \"default\"}}, \"spec\": {{\"serviceAccountName\": \"{account}\", \
         \"containers\": [{{\"name\": \"c\", \"image\": \"i:1\"}}]}}}}\n"
    )
}

// The index holds JSON objects too.
#[test]
fn a_service_account_written_in_json_exists() {
    let cm = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: c\n  namespace: default\n";
    let sa = r#"{"apiVersion": "v1", "kind": "ServiceAccount", "metadata": {"name": "api", "namespace": "default"}}
"#;
    let (known, unknown) = (json_pod("api"), json_pod("missing"));
    let files = [
        ("cm.yaml", cm),
        ("sa.json", sa),
        ("pod.json", known.as_str()),
        ("other.json", unknown.as_str()),
    ];
    let flagged = flagged_files(&files, "k8s-non-existent-service-account");
    assert_eq!(flagged, ["other.json"]);
}

// Helm renders both spellings of a template alike.
#[test]
fn a_template_namespace_matches_quoted_or_not() {
    let sa = "apiVersion: v1\nkind: ServiceAccount\nmetadata:\n  name: api\n  \
              namespace: \"{{ .Release.Namespace }}\"\n";
    let deployment = |account: &str| {
        format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: {account}\n  \
             namespace: {{{{ .Release.Namespace }}}}\nspec:\n  template:\n    spec:\n      \
             serviceAccountName: {account}\n      containers:\n        - name: web\n          \
             image: web:1\n"
        )
    };
    let (known, unknown) = (deployment("api"), deployment("missing"));
    let files = [
        ("sa.yaml", sa),
        ("deploy.yaml", known.as_str()),
        ("other.yaml", unknown.as_str()),
    ];
    let flagged = flagged_files(&files, "k8s-non-existent-service-account");
    assert_eq!(flagged, ["other.yaml"]);
}

/// A namespace line Helm fills in.
const TEMPLATED_NAMESPACE: &str = "  namespace: {{ .Release.Namespace }}\n";

/// A Deployment `web` whose pods carry `app: web`.
/// `namespace` is its namespace line, if any.
fn web_deployment(namespace: &str) -> String {
    format!(
        "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\n{namespace}spec:\n  \
         selector:\n    matchLabels:\n      app: web\n  template:\n    metadata:\n      \
         labels:\n        app: web\n    spec:\n      containers:\n        - name: web\n          \
         image: web:1\n"
    )
}

// Helm installs a templated object beside an unset one.
#[test]
fn a_template_namespace_meets_an_unset_one() {
    let deployment = |namespace: &str, account: &str| {
        format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: {account}\n{namespace}\
             spec:\n  template:\n    spec:\n      serviceAccountName: {account}\n      \
             containers:\n        - name: web\n          image: web:1\n"
        )
    };
    for (account_namespace, namespace) in [("", TEMPLATED_NAMESPACE), (TEMPLATED_NAMESPACE, "")] {
        let sa = format!(
            "apiVersion: v1\nkind: ServiceAccount\nmetadata:\n  name: web\n{account_namespace}"
        );
        let (known, unknown) = (
            deployment(namespace, "web"),
            deployment(namespace, "missing"),
        );
        let files = [
            ("sa.yaml", sa.as_str()),
            ("deploy.yaml", known.as_str()),
            ("other.yaml", unknown.as_str()),
        ];
        let flagged = flagged_files(&files, "k8s-non-existent-service-account");
        assert_eq!(flagged, ["other.yaml"], "{account_namespace:?}");
    }
}

// A templated Service selects the pods of an unset namespace.
#[test]
fn a_template_service_selects_pods_of_an_unset_namespace() {
    let service = |app: &str| {
        format!(
            "apiVersion: v1\nkind: Service\nmetadata:\n  name: {app}\n{TEMPLATED_NAMESPACE}\
             spec:\n  selector:\n    app: {app}\n  ports:\n    - port: 80\n"
        )
    };
    let deployment = web_deployment("");
    let (known, unknown) = (service("web"), service("other"));
    let files = [
        ("deploy.yaml", deployment.as_str()),
        ("svc.yaml", known.as_str()),
        ("other.yaml", unknown.as_str()),
    ];
    let flagged = flagged_files(&files, "k8s-dangling-service");
    assert_eq!(flagged, ["other.yaml"]);
}

// kubectl reads a value of only a tag as empty.
// No pod carries `tier=`, so the Service selects nothing.
#[test]
fn a_selector_value_of_only_a_tag_reads_as_empty() {
    let service = |name: &str, extra: &str| {
        format!(
            "apiVersion: v1\nkind: Service\nmetadata:\n  name: {name}\n  namespace: prod\n\
             spec:\n  selector:\n    app: web\n{extra}  ports:\n    - port: 80\n"
        )
    };
    let deployment = web_deployment("  namespace: prod\n");
    let (tagged, plain) = (service("tagged", "    tier: !!str\n"), service("plain", ""));
    let files = [
        ("deploy.yaml", deployment.as_str()),
        ("tagged.yaml", tagged.as_str()),
        ("plain.yaml", plain.as_str()),
    ];
    let flagged = flagged_files(&files, "k8s-dangling-service");
    assert_eq!(flagged, ["tagged.yaml"]);
}

// kubectl reads each of these items as a plain string.
#[test]
fn rbac_and_capability_items_read_as_kubectl_reads_them() {
    let role = |verbs: &str| {
        format!(
            "apiVersion: rbac.authorization.k8s.io/v1\nkind: Role\nmetadata:\n  name: r\n  \
             namespace: prod\nrules:\n  - apiGroups: [\"\"]\n    resources: [pods, secrets]\n    \
             verbs: {verbs}\n"
        )
    };
    let pod = |drop: &str| {
        format!(
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: p\n  namespace: prod\nspec:\n  \
             containers:\n    - name: c\n      image: i:1\n      securityContext:\n        \
             capabilities:\n          drop: {drop}\n"
        )
    };
    let texts = [
        ("star.yaml", role(r#"["\x2a"]"#)),
        ("create.yaml", role(r#"[!!str "create"]"#)),
        ("read.yaml", role(r#"[&verb "get"]"#)),
        ("drops.yaml", pod("[!!str ALL]")),
        ("keeps.yaml", pod("[NET_RAW]")),
    ];
    let files: Vec<(&str, &str)> = texts
        .iter()
        .map(|(name, text)| (*name, text.as_str()))
        .collect();
    let expected = [
        ("k8s-rbac-no-wildcard-verbs", "star.yaml"),
        ("k8s-rbac-no-create-pods", "create.yaml"),
        ("k8s-rbac-no-secret-access", "read.yaml"),
        ("k8s-require-drop-all-caps", "keeps.yaml"),
    ];
    for (rule, file) in expected {
        assert_eq!(flagged_files(&files, rule), [file], "{rule}");
    }
}

// kubectl keeps the text of a tag it cannot resolve.
#[test]
fn a_local_tag_reads_as_its_text() {
    let pod = "apiVersion: v1\nkind: Pod\nmetadata:\n  name: p\n  namespace: prod\nspec:\n  \
               containers:\n    - name: c\n      image: !x:binary nginx:latest\n  volumes:\n    \
               - name: s\n      hostPath: {path: !x:null /var/run/docker.sock}\n";
    let role = "apiVersion: rbac.authorization.k8s.io/v1\nkind: Role\nmetadata:\n  name: r\n  \
                namespace: prod\nrules:\n  - apiGroups: [\"\"]\n    resources: [!x:null \"*\"]\n    \
                verbs: [!x:null \"*\"]\n";
    let deployment = "apiVersion: apps/v1\nkind: !x:null # {{ x }}\n  Deployment\nmetadata:\n  \
                      name: d\n  namespace: prod\nspec:\n  template:\n    spec:\n      \
                      containers:\n        - name: c\n          image: c:1\n          \
                      securityContext:\n            privileged: true\n";
    let files = [
        ("pod.yaml", pod),
        ("role.yaml", role),
        ("deploy.yaml", deployment),
    ];
    let expected = [
        ("k8s-no-docker-sock-mount", "pod.yaml"),
        ("k8s-no-latest-image-tag", "pod.yaml"),
        ("k8s-rbac-no-wildcard-resources", "role.yaml"),
        ("k8s-rbac-no-wildcard-verbs", "role.yaml"),
        ("k8s-no-privileged-container", "deploy.yaml"),
    ];
    for (rule, file) in expected {
        assert_eq!(flagged_files(&files, rule), [file], "{rule}");
    }
}

// kubectl reads a block scalar as a string.
#[test]
fn a_block_scalar_reads_as_its_text() {
    let pod = "apiVersion: v1\nkind: Pod\nmetadata:\n  name: p\n  namespace: prod\nspec:\n  \
               containers:\n    - name: c\n      image: >-\n        nginx:latest\n  volumes:\n    \
               - name: s\n      hostPath:\n        path: |-\n          /var/run/docker.sock\n";
    let role = "apiVersion: rbac.authorization.k8s.io/v1\nkind: Role\nmetadata:\n  name: r\n  \
                namespace: prod\nrules:\n  - apiGroups: [\"\"]\n    resources: [pods]\n    \
                verbs:\n      - |-\n        *\n";
    let files = [("pod.yaml", pod), ("role.yaml", role)];
    let expected = [
        ("k8s-no-docker-sock-mount", "pod.yaml"),
        ("k8s-no-latest-image-tag", "pod.yaml"),
        ("k8s-rbac-no-wildcard-verbs", "role.yaml"),
    ];
    for (rule, file) in expected {
        assert_eq!(flagged_files(&files, rule), [file], "{rule}");
    }
}

// Binary data, `%` escapes and named handles fail closed.
#[test]
fn a_tag_that_may_change_a_value_is_reported() {
    let map = |head: &str, value: &str| {
        format!(
            "{head}apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: c\n  namespace: prod\n\
             data:\n  a: {value}\n"
        )
    };
    let texts = [
        ("binary.yaml", map("", "!!binary aGk=")),
        ("escaped.yaml", map("", "!!bin%61ry aGk=")),
        (
            "handle.yaml",
            map("%TAG !e! tag:yaml.org,2002:\n---\n", "hi"),
        ),
        ("local.yaml", map("", "!x:binary hi")),
    ];
    let files: Vec<(&str, &str)> = texts
        .iter()
        .map(|(name, text)| (*name, text.as_str()))
        .collect();
    let flagged = flagged_files(&files, NON_CANONICAL);
    assert_eq!(flagged, ["binary.yaml", "escaped.yaml", "handle.yaml"]);
}

// A comment beside a value is no template.
#[test]
fn a_template_in_a_comment_sets_no_field() {
    let commented = "apiVersion: apps/v1
kind: Deployment
metadata:
  name: web
  namespace: !!str # {{ .Release.Namespace }}
    ''
spec:
  strategy:
    rollingUpdate:
      maxUnavailable: !!int # {{ .Values.x }}
        1
  selector:
    matchLabels:
      app: web
  template:
    metadata:
      labels:
        app: web
    spec:
      containers:
        - name: web
          image: web:1.0
          resources:
            requests:
              cpu: !!str # {{ .Values.cpu }}
                ''
              memory: 1Gi
            limits:
              cpu: !!str # {{ .Values.cpu }}
                ''
              memory: 1Gi
          securityContext:
            allowPrivilegeEscalation: !!bool # {{ .Values.x }}
              true
            runAsNonRoot: !!bool # {{ .Values.x }}
              false
            readOnlyRootFilesystem: !!bool # {{ .Values.x }}
              false
          volumeMounts:
            - name: host
              mountPath: /host
              readOnly: !!bool # {{ .Values.x }}
                false
      volumes:
        - name: host
          hostPath:
            path: /var/log
";
    let files = [("commented.yaml", commented)];
    let rules = [
        "k8s-require-explicit-namespace",
        "k8s-require-resource-limits",
        "k8s-require-resource-requests",
        "k8s-rolling-update-zero-unavailable",
        "k8s-disallow-privilege-escalation",
        "k8s-require-run-as-non-root",
        "k8s-require-read-only-root",
        "k8s-no-writable-host-mount",
    ];
    for rule in rules {
        assert_eq!(flagged_files(&files, rule), ["commented.yaml"], "{rule}");
    }
}

// kubectl reads a null label value as empty.
#[test]
fn a_null_label_in_a_selector_reads_as_empty() {
    let policy = |value: &str| {
        format!(
            "{WEB_DEPLOYMENT}---\napiVersion: networking.k8s.io/v1\nkind: NetworkPolicy\n\
             metadata:\n  name: web\nspec:\n  podSelector:\n    matchLabels:\n      \
             app: {value}\n  policyTypes: [Ingress]\n"
        )
    };
    let (null, web) = (policy("~"), policy("web"));
    let files = [("null.yaml", null.as_str()), ("web.yaml", web.as_str())];
    let flagged = flagged_files(&files, "k8s-dangling-network-policy");
    assert_eq!(flagged, ["null.yaml"]);
}
