//! E2E regression tests — one per round of fixes, locking in the fix.

mod common;

use common::{git, write_ts_file};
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


#[test]
fn diff_only_survives_a_non_utf8_file_in_the_diff_issue_8502() {
    // `--staged --diff-only` is the pre-commit gate. A repository that commits
    // an ISO-8859-1 CSV on purpose (0xE9 = `é`) puts undecodable bytes in the
    // diff as soon as that file is touched; the gate must still report the
    // violation on the staged `.ts` line instead of linting nothing.
    let dir = TempDir::new().unwrap();
    let root = dir.path();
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
fn range_scan_diffs_the_repository_at_the_given_path() {
    // `comply --range A B <dir>` from another repository's checkout used to
    // diff the cwd's repository: an empty diff there printed `[]`, a clean
    // verdict for a commit that violates rules.
    let target = TempDir::new().unwrap();
    let root = target.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    fs::write(root.join("a.ts"), "export const one = 1;\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    fs::write(
        root.join("a.ts"),
        "export const one = 1;\nexport const two = a ? b ? 1 : 2 : 3;\n",
    )
    .unwrap();
    git(root, &["commit", "-qam", "nested ternary"]);

    let elsewhere = TempDir::new().unwrap();
    git(elsewhere.path(), &["init", "-q"]);
    git(elsewhere.path(), &["config", "user.email", "t@example.com"]);
    git(elsewhere.path(), &["config", "user.name", "t"]);
    git(elsewhere.path(), &["commit", "-q", "--allow-empty", "-m", "one"]);
    git(elsewhere.path(), &["commit", "-q", "--allow-empty", "-m", "two"]);

    common::comply()
        .current_dir(elsewhere.path())
        .args(["--range", "HEAD~1", "HEAD"])
        .arg(root)
        .assert()
        .stdout(predicate::str::contains("no-nested-ternary"));
}

/// A git repository whose root `comply.toml` disables `no-nested-ternary`,
/// with a last commit adding a nested ternary in `sub/a.ts`.
fn repo_disabling_nested_ternary_in_sub() -> TempDir {
    let target = TempDir::new().unwrap();
    let root = target.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    fs::write(
        root.join("comply.toml"),
        "[rules.no-nested-ternary]\ndisabled = true\n",
    )
    .unwrap();
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("sub/a.ts"), "export const one = 1;\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    fs::write(
        root.join("sub/a.ts"),
        "export const one = 1;\nexport const two = a ? b ? 1 : 2 : 3;\n",
    )
    .unwrap();
    git(root, &["commit", "-qam", "nested ternary"]);
    target
}

#[test]
fn range_scan_of_a_subdirectory_loads_the_repository_comply_toml() {
    let repo = repo_disabling_nested_ternary_in_sub();

    common::comply()
        .current_dir(repo.path())
        .args(["--range", "HEAD~1", "HEAD", "sub"])
        .assert()
        .stdout(predicate::str::contains("no-nested-ternary").not());
}

#[test]
fn full_scan_from_a_subdirectory_loads_the_parent_comply_toml() {
    let repo = repo_disabling_nested_ternary_in_sub();

    common::comply()
        .current_dir(repo.path().join("sub"))
        .arg(".")
        .assert()
        .stdout(predicate::str::contains("no-nested-ternary").not());
}

#[cfg(unix)]
#[test]
fn missing_type_aware_toolchain_is_an_instruction_not_a_crash_issue_8109() {
    // A tsrs whose checker API won't load is a toolchain gap.
    // comply prints the remedy, never a crash banner.
    // The local tsrs-lint shadows a global tsrs, and lacks the API.
    let dir = TempDir::new().unwrap();
    let oxlint = common::fake_oxlint_dir();
    common::install_local_backend(dir.path(), "tsrs", "7.1.0", "tsrs-lint");
    fs::write(
        dir.path().join("tsconfig.json"),
        "{\"compilerOptions\":{\"strict\":true},\"include\":[\"src\"]}\n",
    )
    .unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/index.ts"), "export const one = 1;\n").unwrap();

    // Whether `node` itself or the checker API is what's absent decides which
    // sentence comply prints; both are toolchain gaps and both must exit 2
    // through the actionable path.
    common::comply()
        .env("PATH", common::path_with(&oxlint))
        .arg(dir.path())
        .assert()
        .code(2)
        .stderr(
            predicate::str::contains("comply: type-aware analysis needs Node.js").or(
                predicate::str::contains(
                    "comply: type-aware analysis needs the tsrs checker API",
                )
                .and(predicate::str::contains("npm install -g tsrs@7.1.0")),
            ),
        )
        .stderr(predicate::str::contains("crashed unexpectedly").not())
        .stderr(predicate::str::contains("github.com/rbaumier/comply/issues").not());
}

/// tsrs reports UTF-16 offsets past a non-ASCII template literal.
/// The Go checker comply once used reported UTF-8 byte offsets there.
/// They flagged `typeof Deno` and missed `?? undefined`.
/// Both type an undeclared name `any`.
#[test]
#[ignore = "needs oxlint on PATH and a real tsrs (comply installs it with npm)"]
fn tsrs_checker_reports_utf16_positions_past_non_ascii_text() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("tsconfig.json"),
        r#"{"compilerOptions":{"strict":true,"target":"es2022","module":"esnext","moduleResolution":"bundler","noEmit":true},"include":["src"]}"#,
    )
    .unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("src/a.ts"),
        "export const msg = (n: number): string => `\u{274c} \u{e9}chec ${n} \u{26a0}\u{fe0f} \u{2014} r\u{e9}essayer`;\n\
         declare const Deno: any;\n\
         export const isDeno = typeof Deno !== \"undefined\";\n\
         export function f(x: string | null): string | null {\n\
         \x20 return x ?? null;\n\
         }\n\
         export function g(y: number | undefined): number | undefined {\n\
         \x20 return y ?? undefined;\n\
         }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/undeclared.ts"),
        "// @ts-nocheck\n\
         export const u1 = typeof undeclaredName === \"string\";\n\
         export function h(): boolean {\n\
         \x20 return \"k\" in undeclaredObject;\n\
         }\n",
    )
    .unwrap();

    let output = common::comply()
        .args(["--json", "."])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let diagnostics: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)));
    let mut sidecar: Vec<String> = diagnostics
        .iter()
        .filter(|d| {
            [
                "no-redundant-nullish-coalescing-null",
                "ts-no-typeof-operator",
                "ts-no-in-operator",
            ]
            .contains(&d["ruleId"].as_str().unwrap())
        })
        .map(|d| {
            let file = d["path"].as_str().unwrap().rsplit('/').next().unwrap();
            format!("{file}:{}:{} {}", d["line"], d["column"], d["ruleId"].as_str().unwrap())
        })
        .collect();
    sidecar.sort();
    assert_eq!(
        sidecar,
        [
            "a.ts:5:10 no-redundant-nullish-coalescing-null",
            "a.ts:8:10 no-redundant-nullish-coalescing-null",
            "undeclared.ts:2:19 ts-no-typeof-operator",
            "undeclared.ts:4:10 ts-no-in-operator",
        ]
    );
}

/// Enables the two opt-in French copy rules.
const COPY_RULES_TOML: &str = "[rules.french-nbsp-before-punctuation]\ndisabled = false\n\
    [rules.copy-apostrophe-style]\ndisabled = false\n";

#[test]
fn fix_rewrites_each_copy_finding_in_its_context_issue_8610() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(root.join("comply.toml"), COPY_RULES_TOML).unwrap();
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
    fs::write(root.join("comply.toml"), COPY_RULES_TOML).unwrap();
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

#[test]
fn staged_diff_only_fix_leaves_unchanged_lines_issue_8610() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    fs::create_dir(root.join("web")).unwrap();
    fs::write(root.join("comply.toml"), COPY_RULES_TOML).unwrap();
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
    git(root, &["add", "-A"]);

    common::comply()
        .current_dir(root)
        .args(["--staged", "--diff-only", "--fix"])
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
    fs::write(
        root.join("a.ts"),
        "export function f() { var x = 1; return x; }\n",
    )
    .unwrap();

    common::comply()
        .arg("--fix")
        .arg(root)
        .assert()
        .stderr(predicate::str::contains("comply: ran 1 fixer(s)"));
    let ts = fs::read_to_string(root.join("a.ts")).unwrap();
    assert!(!ts.contains("var "), "{ts}");
}

#[test]
fn fix_leaves_file_whose_fix_breaks_parse_issue_8610() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("comply.toml"),
        "[rules.copy-apostrophe-style]\ndisabled = false\nstyle = \"straight\"\n",
    )
    .unwrap();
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

/// A git repository with `a.ts` committed, ready for staged changes.
fn repo_with_committed_original_8611() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    fs::write(root.join("a.ts"), duplicated_module_8611()).unwrap();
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
    fs::write(root.join("a.ts"), duplicated_module_8611()).unwrap();
    fs::write(root.join("b.ts"), duplicated_module_8611()).unwrap();
    git(root, &["add", "a.ts", "b.ts"]);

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

/// Output of `comply --staged --diff-only` in `root`.
/// Its cache lives under `cache_home`.
/// A regular file as `cache_home` leaves comply without cache.
fn staged_output_8705(
    root: &std::path::Path,
    cache_home: &std::path::Path,
) -> std::process::Output {
    common::comply()
        .current_dir(root)
        .env("XDG_CACHE_HOME", cache_home)
        .args(["--staged", "--diff-only"])
        .output()
        .unwrap()
}

/// Stdout of `staged_output_8705`.
fn staged_scan_8705(root: &std::path::Path, cache_home: &std::path::Path) -> String {
    String::from_utf8(staged_output_8705(root, cache_home).stdout).unwrap()
}

/// Temp dir, a no-cache file path, a cache home.
fn caches_8705() -> (TempDir, std::path::PathBuf, std::path::PathBuf) {
    let caches = TempDir::new().unwrap();
    let no_cache = caches.path().join("not-a-dir");
    fs::write(&no_cache, "").unwrap();
    let cache_home = caches.path().join("cache");
    (caches, no_cache, cache_home)
}

/// The `comply/cross-file/*/*.bin` files under `cache_home`.
fn cache_files_8705(cache_home: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Ok(project_dirs) = fs::read_dir(cache_home.join("comply/cross-file")) else {
        return Vec::new();
    };
    let mut files: Vec<_> = project_dirs
        .flat_map(|dir| fs::read_dir(dir.unwrap().path()).unwrap())
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "bin"))
        .collect();
    files.sort();
    files
}

/// The 8611 repository with a staged copy `b.ts` of `a.ts`.
fn repo_with_staged_copy_8705() -> TempDir {
    let dir = repo_with_committed_original_8611();
    fs::write(dir.path().join("b.ts"), duplicated_module_8611()).unwrap();
    git(dir.path(), &["add", "b.ts"]);
    dir
}

#[test]
fn staged_duplicates_match_across_cold_warm_and_no_cache_issue_8705() {
    let dir = repo_with_staged_copy_8705();
    let (_caches, no_cache, cache_home) = caches_8705();

    let uncached = staged_scan_8705(dir.path(), &no_cache);
    let cold = staged_scan_8705(dir.path(), &cache_home);
    let warm = staged_scan_8705(dir.path(), &cache_home);

    for rule in [
        "no-clones",
        "no-duplicate-comments",
        "no-duplicate-function",
    ] {
        let tag = format!("[{rule}]");
        assert!(
            uncached
                .lines()
                .any(|line| line.contains("b.ts:") && line.contains(&tag)),
            "{rule} missing on b.ts: {uncached}"
        );
    }
    assert_eq!(cold, uncached);
    assert_eq!(warm, uncached);
}

#[test]
fn warm_staged_scan_reuses_cache_without_rewriting_issue_8705() {
    let dir = repo_with_staged_copy_8705();
    let (_caches, _no_cache, cache_home) = caches_8705();

    staged_scan_8705(dir.path(), &cache_home);
    let written = cache_files_8705(&cache_home);
    // A rewrite renames a new file into place; a read only bumps the mtime.
    let inodes = |files: &[std::path::PathBuf]| -> Vec<u64> {
        use std::os::unix::fs::MetadataExt;
        files
            .iter()
            .map(|file| fs::metadata(file).unwrap().ino())
            .collect()
    };
    let after_cold = inodes(&written);
    staged_scan_8705(dir.path(), &cache_home);

    assert!(!written.is_empty(), "no cache file written");
    assert_eq!(cache_files_8705(&cache_home), written);
    assert_eq!(inodes(&written), after_cold);
}

#[test]
fn edited_unchanged_file_is_reanalysed_issue_8705() {
    let dir = repo_with_staged_copy_8705();
    let (_caches, no_cache, cache_home) = caches_8705();
    staged_scan_8705(dir.path(), &cache_home);

    fs::write(dir.path().join("a.ts"), "export const unrelated = 1;\n").unwrap();
    let warm = staged_scan_8705(dir.path(), &cache_home);

    assert_eq!(warm, staged_scan_8705(dir.path(), &no_cache));
    for rule in [
        "no-clones",
        "no-duplicate-comments",
        "no-duplicate-function",
    ] {
        assert!(!warm.contains(rule), "{rule} reported: {warm}");
    }
}

#[test]
fn lowered_threshold_discards_cached_pass_data_issue_8705() {
    let dir = repo_with_staged_copy_8705();
    let (_caches, no_cache, cache_home) = caches_8705();
    let config = dir.path().join("comply.toml");
    fs::write(
        &config,
        "[rules.no-duplicate-function]\nmin_body_tokens = 100000\n\n[rules.no-duplicate-comments]\nmin_words = 100000\n",
    )
    .unwrap();
    staged_scan_8705(dir.path(), &cache_home);

    fs::remove_file(&config).unwrap();
    let warm = staged_scan_8705(dir.path(), &cache_home);

    assert_eq!(warm, staged_scan_8705(dir.path(), &no_cache));
    for rule in ["no-duplicate-function", "no-duplicate-comments"] {
        let tag = format!("[{rule}]");
        assert!(
            warm.lines()
                .any(|line| line.contains("b.ts:") && line.contains(&tag)),
            "{rule} missing on b.ts: {warm}"
        );
    }
}

#[test]
fn rebuilt_binary_discards_cached_pass_data_issue_8705() {
    let dir = repo_with_staged_copy_8705();
    let (caches, _no_cache, cache_home) = caches_8705();
    let binary = caches.path().join("comply-copy");
    fs::copy(assert_cmd::cargo::cargo_bin("comply"), &binary).unwrap();
    let run = || -> String {
        let out = assert_cmd::Command::new(&binary)
            .current_dir(dir.path())
            .env("HOME", env!("CARGO_TARGET_TMPDIR"))
            .env("XDG_CACHE_HOME", &cache_home)
            .args(["--staged", "--diff-only"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let cache_bytes = || -> Vec<Vec<u8>> {
        cache_files_8705(&cache_home)
            .iter()
            .map(|file| fs::read(file).unwrap())
            .collect()
    };
    let cold = run();
    let before = cache_bytes();

    let rebuilt_at =
        fs::metadata(&binary).unwrap().modified().unwrap() + std::time::Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(&binary)
        .unwrap()
        .set_modified(rebuilt_at)
        .unwrap();
    let after_rebuild = run();

    assert!(!before.is_empty(), "no cache file written");
    assert_ne!(cache_bytes(), before);
    assert_eq!(after_rebuild, cold);
}

#[test]
fn truncated_cache_file_runs_normally_issue_8705() {
    let dir = repo_with_staged_copy_8705();
    let (_caches, no_cache, cache_home) = caches_8705();
    staged_scan_8705(dir.path(), &cache_home);
    let written = cache_files_8705(&cache_home);
    assert!(!written.is_empty(), "no cache file written");
    for file in &written {
        let half = fs::metadata(file).unwrap().len() / 2;
        fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_len(half)
            .unwrap();
    }

    let truncated = staged_output_8705(dir.path(), &cache_home);
    let uncached = staged_output_8705(dir.path(), &no_cache);

    assert_eq!(truncated.status.code(), uncached.status.code());
    assert_eq!(truncated.stdout, uncached.stdout);
    let stderr = String::from_utf8_lossy(&truncated.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(!stderr.contains("crashed unexpectedly"), "{stderr}");
}

#[test]
fn concurrent_staged_scans_match_no_cache_issue_8705() {
    let dir = repo_with_staged_copy_8705();
    let (_caches, no_cache, cache_home) = caches_8705();
    let uncached = staged_scan_8705(dir.path(), &no_cache);

    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| staged_scan_8705(dir.path(), &cache_home));
        let second = scope.spawn(|| staged_scan_8705(dir.path(), &cache_home));
        (first.join().unwrap(), second.join().unwrap())
    });

    assert_eq!(first, uncached);
    assert_eq!(second, uncached);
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

/// One member failing to compile must not hide another member's lints.
///
/// Deterministic without timing: with one job, cargo dequeues the ready unit
/// with the most dependents first. `a`'s lib has two (its bin and bin test),
/// `b`'s lib none, so `a` fails first and, without `--keep-going`, cargo never
/// starts `b`. No build script, no sleep. This relies on cargo's priority
/// heuristic: after a toolchain bump, re-check that it fails without the flag.
#[test]
fn clippy_keeps_linting_members_after_one_fails_to_compile() {
    let dir = TempDir::new().unwrap();
    let member = |name: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
    };
    for (path, content) in [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n".to_owned(),
        ),
        ("a/Cargo.toml", member("a")),
        (
            "a/src/lib.rs",
            "pub fn f() -> u32 {\n    \"x\"\n}\n".to_owned(),
        ),
        (
            "a/src/main.rs",
            "fn main() {\n    let _ = a::f();\n}\n".to_owned(),
        ),
        ("b/Cargo.toml", member("b")),
        (
            "b/src/lib.rs",
            "pub fn is_empty_bytes(v: &[u8]) -> bool {\n    v.len() == 0\n}\n".to_owned(),
        ),
    ] {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    let output = common::comply()
        .current_dir(dir.path())
        .args(["--json", "--jobs", "1", "."])
        .output()
        .unwrap();

    let diagnostics: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)));
    assert!(
        diagnostics.iter().any(|d| d["ruleId"] == "clippy::len_zero"
            && d["path"]
                .as_str()
                .is_some_and(|p| p.ends_with("b/src/lib.rs"))),
        "{diagnostics:#?}"
    );
}

#[test]
fn clippy_config_from_comply_toml_applies_when_scanning_a_subdirectory() {
    let dir = rust_crate(&[
        (
            "comply.toml",
            "[clippy]\ndisallowed-methods = [{ path = \"std::env::var\", reason = \"read Config\" }]\n",
        ),
        ("src/lib.rs", "pub mod sub;\n"),
        (
            "src/sub.rs",
            "pub fn home() -> Option<String> {\n    std::env::var(\"HOME\").ok()\n}\n",
        ),
    ]);

    common::comply()
        .current_dir(dir.path().join("src"))
        .arg(".")
        .assert()
        .stdout(predicate::str::contains("clippy::disallowed_methods"))
        .stdout(predicate::str::contains("read Config"));
}

#[test]
fn project_clippy_toml_stops_comply_before_clippy_issue_8614() {
    let dir = rust_crate(&[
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

/// The #755 repo: `page.ts` imports `hooks.ts` through an alias.
/// The last commit edits `page.ts` only.
/// Its line 3 adds a deliberate `JSON.parse` member read.
fn alias_repo_755() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    fs::write(root.join("package.json"), "{\"name\":\"t\"}\n").unwrap();
    fs::write(
        root.join("tsconfig.json"),
        "{\"compilerOptions\":{\"strict\":true,\
         \"paths\":{\"@/*\":[\"./src/*\"]}},\"include\":[\"src\"]}\n",
    )
    .unwrap();
    // The sidecar rules are off: the #755 checks need no fake checker API here.
    fs::write(
        root.join("comply.toml"),
        "[rules.no-duplicate-type-definition]\ndisabled = true\n\
         [rules.no-redundant-nullish-coalescing-null]\ndisabled = true\n\
         [rules.ts-no-in-operator]\ndisabled = true\n\
         [rules.ts-no-typeof-operator]\ndisabled = true\n",
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("src/hooks.ts"),
        "export function useUser(): { name: string } {\n  return { name: \"a\" };\n}\n",
    )
    .unwrap();
    let page =
        "import { useUser } from \"@/hooks\";\nexport const name: string = useUser().name;\n";
    fs::write(root.join("src/page.ts"), page).unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    fs::write(
        root.join("src/page.ts"),
        format!("{page}export const raw = JSON.parse(\"{{}}\").x;\n"),
    )
    .unwrap();
    git(root, &["commit", "-qam", "edit page"]);
    dir
}

#[cfg(unix)]
#[test]
fn partial_scan_passes_only_changed_ts_files_to_type_aware_backend_issue_8700() {
    let repo = alias_repo_755();
    let oxlint = common::fake_oxlint_dir();

    common::comply()
        .current_dir(repo.path())
        .env("PATH", common::path_with(&oxlint))
        .arg("--last-commit")
        .assert()
        .stderr(predicate::str::contains("crashed unexpectedly").not());

    let argv = fs::read_to_string(oxlint.path().join("argv.log")).unwrap();
    let type_aware: Vec<&str> = argv
        .lines()
        .filter(|l| l.contains("--type-aware"))
        .collect();
    assert!(!type_aware.is_empty(), "no type-aware oxlint call:\n{argv}");
    for line in type_aware {
        assert!(line.contains("page.ts"), "{line}");
        assert!(!line.contains("hooks.ts"), "unchanged file linted: {line}");
    }
}

#[test]
fn alias_import_from_unchanged_file_has_no_unsafe_fp_issue_755() {
    let repo = alias_repo_755();
    let out = common::comply()
        .current_dir(repo.path())
        .arg("--last-commit")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let unsafe_lines: Vec<&str> = stdout
        .lines()
        .filter(|l| l.contains("no-unsafe-"))
        .collect();
    assert!(
        !unsafe_lines.is_empty(),
        "type-aware pass did not run:\n{stdout}"
    );
    for line in unsafe_lines {
        assert!(
            line.contains("page.ts:3:"),
            "no-unsafe off the JSON.parse line: {line}"
        );
    }
}

#[test]
fn timings_prints_project_index_on_full_and_partial_runs_issue_8704() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "t@example.com"]);
    git(root, &["config", "user.name", "t"]);
    fs::write(root.join("a.ts"), "export const one = 1;\n").unwrap();
    fs::write(root.join("b.ts"), "export const two = 2;\n").unwrap();
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "init"]);
    fs::write(
        root.join("a.ts"),
        "export const one = 1;\nexport const three = 3;\n",
    )
    .unwrap();
    git(root, &["commit", "-qam", "edit a"]);

    for run_args in [vec!["--timings", "."], vec!["--timings", "--last-commit"]] {
        common::comply()
            .current_dir(root)
            .args(&run_args)
            .assert()
            .stderr(predicate::str::contains("project index"));
    }
}

#[cfg(unix)]
#[test]
fn sidecar_failure_fails_the_run_despite_other_findings_issue_8703() {
    // Other phases' findings never downgrade the sidecar error to exit 1.
    // The local tsrs serves no checker API.
    let dir = TempDir::new().unwrap();
    let oxlint = common::fake_oxlint_dir();
    common::install_local_backend(dir.path(), "tsrs", "7.1.0", "tsrs-lint");
    fs::write(
        dir.path().join("tsconfig.json"),
        "{\"compilerOptions\":{\"strict\":true},\"include\":[\"src\"]}\n",
    )
    .unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("src/index.ts"),
        "export const pick = (a: boolean, b: boolean) => (a ? b ? 1 : 2 : 3);\n",
    )
    .unwrap();

    common::comply()
        .env("PATH", common::path_with(&oxlint))
        .arg(dir.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "comply: type-aware analysis needs",
        ))
        .stderr(predicate::str::contains("crashed unexpectedly").not());

    // Without a tsconfig the sidecar returns nothing: the findings surface.
    fs::remove_file(dir.path().join("tsconfig.json")).unwrap();
    common::comply()
        .env("PATH", common::path_with(&oxlint))
        .arg(dir.path())
        .assert()
        .code(1)
        .stdout(predicate::str::contains("no-nested-ternary"));
}
