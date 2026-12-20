//! oxlint subprocess — invokes oxlint on TS/JS files and converts JSON output
//! into unified Diagnostic structs.
//!
//! How it works:
//! 1. `check()` finds oxlint and enforces its minimum version.
//!    The type-aware group runs on the tsrs `crate::tsrs` resolves.
//! 2. `lint_files()` collects every `Backend::Oxlint` binding from the rule
//!    registry, passes them to `oxlint_config::generate` to produce the
//!    runtime config, then invokes `oxlint --format json -c <config>` with
//!    file paths terminated by `--` (so paths starting with `-` don't look
//!    like flags).
//! 3. Parses the JSON envelope from raw bytes and remaps each diagnostic's
//!    rule-id + severity through the comply registry so users see
//!    `[no-floating-promises]` instead of `typescript(no-floating-promises)`.

mod options;
mod remap;
mod schema;

pub use options::for_rule as options_for;

use anyhow::{Context, Result, bail};
use rustc_hash::FxHashMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::diagnostic::{Diagnostic, Severity};
use crate::files::SourceFile;
use crate::project::ProjectCtx;
use crate::rules::meta::RuleMeta;
use crate::toolchain::{ToolchainError, drain_and_wait, find_on_path, require_at_least};
use crate::tsrs::Tsrs;
use schema::{OxlintDiag, OxlintOutput};

/// Argument bytes per oxlint call: ¾ of macOS's 1 MiB `ARG_MAX`.
/// The rest holds env, flags, and the node wrapper's re-exec.
/// Each extra type-aware batch rebuilds the TypeScript program.
const ARGS_BYTES_MAX: usize = 768 * 1024;
const OXLINT_BATCH_TIMEOUT: Duration = Duration::from_secs(45);

/// Older oxlint releases silently skip rules comply delegates.
const OXLINT_FLOOR: &str = "1.92";
const OXLINT_VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// Find oxlint on `path_env` and enforce its minimum version.
pub fn check(path_env: Option<&OsStr>) -> Result<(), ToolchainError> {
    let Some(oxlint) = find_on_path("oxlint", path_env) else {
        return Err(ToolchainError::Missing {
            what: "oxlint is required to lint TypeScript/JavaScript but was not found".to_owned(),
            install_cmd: "npm install -g oxlint".to_owned(),
        });
    };
    let oxlint_version = Command::new(&oxlint)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()
        .and_then(|child| drain_and_wait(child, OXLINT_VERSION_TIMEOUT).ok().flatten())
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .ok_or_else(|| ToolchainError::Unusable {
            what: format!("`{} --version` failed", oxlint.display()),
        })?;
    // oxlint prints `Version: 1.98.0`.
    let oxlint_version = oxlint_version
        .strip_prefix("Version:")
        .unwrap_or(&oxlint_version)
        .trim();
    require_at_least(
        "oxlint",
        oxlint_version,
        &oxlint,
        OXLINT_FLOOR,
        "npm install -g oxlint",
    )
}

/// A delegated rule key, its comply rule, and its severity.
type Binding = (&'static str, &'static RuleMeta, Severity);

/// The oxlint groups that need no `ProjectCtx`, ready for [`finish_with_project`].
pub struct Projectless {
    diagnostics: Vec<Diagnostic>,
    module_aware: Vec<Binding>,
}

/// Run the syntactic and type-aware oxlint groups.
/// Neither reads the project, so this runs before it loads.
///
/// `tsrs` gates the type-aware rules and `--type-aware`.
/// oxlint receives its `tsrs-lint` through `OXLINT_TSGOLINT_PATH`.
#[must_use = "diagnostics from oxlint must be reported"]
pub fn lint_files_projectless(
    files: &[&SourceFile],
    config: &crate::config::Config,
    tsrs: Option<&Tsrs>,
) -> Result<Projectless> {
    if files.is_empty() {
        return Ok(Projectless {
            diagnostics: Vec::new(),
            module_aware: Vec::new(),
        });
    }
    let LiveGroups {
        standard: standard_oxlint,
        module_aware,
        type_aware: tsgolint_bindings,
    } = live_groups(config, tsrs.is_some());

    let type_aware_ts = type_aware_files(files);
    // The type-aware group is the long pole.
    // It runs beside the syntactic group.
    let (standard, type_aware) = std::thread::scope(|scope| {
        let type_aware = scope.spawn(|| {
            if type_aware_ts.is_empty() || tsgolint_bindings.is_empty() {
                return Ok(Vec::new());
            }
            lint_files_with_bindings(&type_aware_ts, config, &tsgolint_bindings, tsrs)
        });
        let standard = if standard_oxlint.is_empty() {
            Ok(Vec::new())
        } else {
            lint_files_with_bindings(files, config, &standard_oxlint, None)
        };
        let type_aware = type_aware
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
        (standard, type_aware)
    });
    let mut diagnostics = standard?;
    diagnostics.extend(type_aware?);
    Ok(Projectless {
        diagnostics,
        module_aware,
    })
}

/// The delegated rules each oxlint group runs.
/// An empty group spawns no oxlint process.
struct LiveGroups {
    standard: Vec<Binding>,
    /// Needs the project, so it runs in [`finish_with_project`].
    module_aware: Vec<Binding>,
    /// Runs under `--type-aware`, where tsrs-lint builds the TypeScript program.
    type_aware: Vec<Binding>,
}

/// Split the registry into the oxlint groups.
/// Rules the config disables are left out.
fn live_groups(config: &crate::config::Config, is_type_aware: bool) -> LiveGroups {
    let mut oxlint_bindings = crate::rules::collect_oxlint_bindings();
    crate::rules::retain_live_bindings(&mut oxlint_bindings, config);
    let mut type_aware = if is_type_aware {
        crate::rules::collect_tsgolint_bindings()
    } else {
        Vec::new()
    };
    crate::rules::retain_live_bindings(&mut type_aware, config);
    let (module_aware, standard) = oxlint_bindings
        .into_iter()
        .partition(|(key, _, _)| is_require_import_rule(key));
    LiveGroups {
        standard,
        module_aware,
        type_aware,
    }
}

/// Run the module-aware oxlint group, which needs the project.
/// Then drop the delegated diagnostics the project exempts.
/// Generated and minified files are exempt too.
#[must_use = "diagnostics from oxlint must be reported"]
pub fn finish_with_project(
    files: &[&SourceFile],
    config: &crate::config::Config,
    project: &ProjectCtx,
    projectless: Projectless,
) -> Result<Vec<Diagnostic>> {
    let Projectless {
        diagnostics: mut all,
        module_aware,
    } = projectless;
    let esm = es_module_files(files, project);
    if !esm.is_empty() && !module_aware.is_empty() {
        all.extend(lint_files_with_bindings(&esm, config, &module_aware, None)?);
    }

    let mut source_cache: FxHashMap<PathBuf, Option<String>> = FxHashMap::default();

    // Generated and minified files are exempt from every rule, native and
    // delegated alike (the native engine drops them at `dispatch_with_lang` via
    // the `is_generated` / `is_minified` gate). oxlint runs as an external
    // subprocess that never sees that gate, so apply the same exemption to its
    // diagnostics here. A path signal (e.g. `routeTree.gen.ts`, a `generated/`
    // segment) is decisive on its own; otherwise scan the source for a codegen
    // banner (e.g. ANTLR's `// Generated from … by …`) or minified/compiled
    // content (e.g. suffix-less Emscripten output whose lines run thousands of
    // characters), so the delegated rules drop them exactly as the engine does.
    all.retain(|d| {
        if crate::rules::file_ctx::is_generated_path(d.path.as_ref()) {
            return false;
        }
        let source = source_cache
            .entry(d.path.to_path_buf())
            .or_insert_with(|| std::fs::read_to_string(d.path.as_ref()).ok())
            .as_deref();
        let Some(source) = source else {
            return true;
        };
        !crate::rules::file_ctx::is_generated_content(source)
            && !crate::rules::file_ctx::scan_minified(d.path.as_ref(), source)
    });

    let filters = crate::rules::collect_delegated_post_filters();
    if !filters.is_empty() {
        all.retain(|d| {
            let Some(filter_vec) = filters.get(d.rule_id.as_ref()) else {
                return true;
            };
            let source = source_cache
                .entry(d.path.to_path_buf())
                .or_insert_with(|| std::fs::read_to_string(d.path.as_ref()).ok())
                .as_deref();
            filter_vec
                .iter()
                .all(|f| f.keep_with_project(d, source, project))
        });
    }

    all.retain(|d| keep_delegated_diagnostic(d.rule_id.as_ref(), d.path.as_ref()));

    all.retain(|d| keep_jest_no_export(d, project));

    Ok(all)
}

/// `jest-no-export` flags every `export` from a `.spec.`/`.test.` file because a
/// test runner would re-execute the file's tests when another module imports it.
/// But a spec file that doubles as a shared-fixture provider — co-locating a
/// fixture (e.g. node-redis's `MATH_FUNCTION` Lua-script definition) and a helper
/// (`loadMathFunction`) with the command it tests, then exporting them to sibling
/// spec files — exports those bindings on purpose.
///
/// The exemption is file-level: when *any* of the file's exports is imported by
/// *another* test file, every `jest-no-export` diagnostic on that file is
/// dropped. A cross-spec import is the signal that the file is a deliberate
/// shared-fixture provider, not a leak. Imports from non-test files are not
/// considered — a production module importing a test file's export is a separate
/// problem and must not silence this rule.
///
/// Limitation: a fixture consumed only through a namespace import
/// (`import * as ns from './foo.spec'`) is not seen here — `get_usages` does not
/// record namespace imports per name — so such a file is still flagged.
fn keep_jest_no_export(diag: &Diagnostic, project: &ProjectCtx) -> bool {
    if diag.rule_id.as_ref() != "jest-no-export" {
        return true;
    }
    let index = project.import_index();
    // Single-file invocations (LSP, `comply path/to/file.spec.ts`) index only the
    // checked file, so no cross-spec consumer can ever be seen. Fall back to the
    // default behaviour rather than silence a real leak we simply can't disprove.
    if index.total_files() < 2 {
        return true;
    }
    let canon = index.canonical(diag.path.as_ref());
    let imported_by_another_test_file = index.get_exports(&canon).iter().any(|export| {
        index
            .get_usages(&canon, &export.name)
            .iter()
            .any(|usage| usage.importer != canon && is_jest_test_file(&usage.importer))
    });
    !imported_by_another_test_file
}

fn is_require_import_rule(key: &str) -> bool {
    key == "typescript/no-require-imports"
}

/// The delegated eslint-plugin-jest rule ids (see `rules::delegated::jest`).
/// oxlint runs them on every TS/JS file, but they only make sense on files
/// the test runner executes.
fn is_jest_delegated_rule(rule_id: &str) -> bool {
    matches!(rule_id, "jest-no-export" | "jest-consistent-test-it")
}

/// True for a file the jest/vitest runner actually executes: its name carries a
/// `.test.`/`.spec.` infix (case-insensitive), e.g. `foo.test.ts`,
/// `foo.spec.tsx`. A helper module that merely re-exports a parametrised
/// `it`/`test` wrapper (`test-helpers/tx-test.ts`) has no such infix and is not
/// a test file.
fn is_jest_test_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            name.contains(".test.") || name.contains(".spec.")
        })
}

/// eslint-plugin-jest rules are only meaningful on actual jest/vitest test
/// files (executed by the runner), not on helper modules that re-export a
/// parametrised `it`/`test` wrapper. A delegated `jest-*` diagnostic on a
/// non-test file (e.g. a `test-helpers/tx-test.ts` wrapper) is a false
/// positive, so keep jest diagnostics only on test files.
fn keep_delegated_diagnostic(rule_id: &str, path: &Path) -> bool {
    if is_jest_delegated_rule(rule_id) && !is_jest_test_file(path) {
        return false;
    }
    true
}

fn es_module_files<'a>(files: &[&'a SourceFile], project: &ProjectCtx) -> Vec<&'a SourceFile> {
    files
        .iter()
        .copied()
        .filter(|file| crate::rules::module_system::is_es_module_context(&file.path, project))
        .collect()
}

fn type_aware_files<'a>(files: &[&'a SourceFile]) -> Vec<&'a SourceFile> {
    files
        .iter()
        .copied()
        .filter(|file| {
            matches!(
                file.language,
                crate::files::Language::TypeScript | crate::files::Language::Tsx
            )
        })
        .collect()
}

fn lint_files_with_bindings(
    files: &[&SourceFile],
    config: &crate::config::Config,
    bindings: &[Binding],
    tsrs: Option<&Tsrs>,
) -> Result<Vec<Diagnostic>> {
    let rule_entries: Vec<crate::oxlint_config::RuleEntry> = bindings
        .iter()
        .map(|(key, _, sev)| (*key, *sev, options::for_rule(key, config)))
        .collect();
    let oxlint_config = crate::oxlint_config::generate(&rule_entries)?;
    let remap = remap::build_table(bindings);

    // Each call pays oxlint's start-up. Split at ARG_MAX only.
    // No delegated rule is cross-file.
    let lint_batch = |batch: &[&SourceFile]| {
        let output = invoke_oxlint(batch, Some(oxlint_config.path()), tsrs)?;
        parse_json_bytes(&output.stdout, &output.stderr, &remap)
    };
    let mut all = Vec::with_capacity(files.len());
    for batch in arg_batches(files) {
        all.extend(halve_past_arg_max(batch, &lint_batch)?);
    }
    Ok(all)
}

/// Run `lint_batch`, halving it while the OS rejects its arguments.
/// A small `ulimit -s` on Linux lowers `ARG_MAX` below `ARGS_BYTES_MAX`.
fn halve_past_arg_max<T>(
    files: &[&SourceFile],
    lint_batch: &impl Fn(&[&SourceFile]) -> Result<Vec<T>>,
) -> Result<Vec<T>> {
    match lint_batch(files) {
        Err(err) if files.len() > 1 && is_arg_list_too_long(&err) => {
            let (head, tail) = files.split_at(files.len().div_ceil(2));
            let mut all = halve_past_arg_max(head, lint_batch)?;
            all.extend(halve_past_arg_max(tail, lint_batch)?);
            Ok(all)
        }
        result => result,
    }
}

fn is_arg_list_too_long(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::ArgumentListTooLong)
    })
}

/// Fewest contiguous batches whose arguments fit `ARGS_BYTES_MAX`.
fn arg_batches<'a>(files: &'a [&'a SourceFile]) -> Vec<&'a [&'a SourceFile]> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut bytes = 0_usize;
    for (index, file) in files.iter().enumerate() {
        // The kernel counts the string, its NUL, and its pointer.
        let cost = file
            .path
            .as_os_str()
            .len()
            .saturating_add(1)
            .saturating_add(size_of::<usize>());
        if index > start && bytes.saturating_add(cost) > ARGS_BYTES_MAX {
            batches.push(&files[start..index]);
            start = index;
            bytes = 0;
        }
        bytes = bytes.saturating_add(cost);
    }
    if start < files.len() {
        batches.push(&files[start..]);
    }
    batches
}

/// Spawn oxlint as a subprocess and validate exit status.
///
/// `--type-aware` is only passed for type-aware batches: it forces oxlint to
/// build the TypeScript program (slow), so the syntactic-rule batches run
/// without it.
fn invoke_oxlint(
    files: &[&SourceFile],
    config_path: Option<&Path>,
    tsrs: Option<&Tsrs>,
) -> Result<std::process::Output> {
    let mut cmd = Command::new("oxlint");
    cmd.args(["--format", "json"]);
    cmd.arg(format!("--threads={}", rayon::current_num_threads()));
    if let Some(tsrs) = tsrs {
        // oxlint's name for its type-aware linter; overrides its own lookup.
        cmd.arg("--type-aware")
            .env("OXLINT_TSGOLINT_PATH", &tsrs.lint_bin);
    }
    if let Some(cfg) = config_path {
        cmd.arg("-c").arg(cfg);
    }
    // `--` terminates option parsing so file paths starting with `-` are not
    // interpreted as flags by oxlint.
    cmd.arg("--");
    for f in files {
        cmd.arg(&f.path);
    }

    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to invoke oxlint — install it with: npm install -g oxlint")?;
    let output =
        drain_and_wait(child, OXLINT_BATCH_TIMEOUT)?.ok_or_else(|| timeout_error(files.len()))?;

    // oxlint exits 1 when violations are found — that is normal, not an error.
    if !output.status.success() && output.status.code() != Some(1) {
        let checker = tsrs.map_or_else(String::new, |tsrs| {
            format!(
                " Its type-aware checker is {} {}; {}.",
                tsrs.lint_bin.display(),
                tsrs.version,
                tsrs.repair_hint()
            )
        });
        bail!(
            "oxlint crashed (exit {}): {}{checker}",
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(output)
}

fn timeout_error(file_count: usize) -> ToolchainError {
    ToolchainError::Unusable {
        what: format!(
            "oxlint timed out after {}s on {file_count} file(s); comply refuses a partial scan",
            OXLINT_BATCH_TIMEOUT.as_secs()
        ),
    }
}

/// Parse oxlint JSON output bytes into unified Diagnostic structs.
///
/// One recovery sits ahead of the error path, because one file oxlint chokes
/// on must not cost the whole batch its diagnostics: oxlint's `--format json`
/// writer copies source text into `message` without escaping it, so a file
/// holding a raw control byte (an ANSI golden fixture, say) yields JSON that
/// RFC 8259 forbids. The output is otherwise well-formed, so a rewrite that
/// escapes those bytes is retried before giving up. This recovery is silent:
/// it is complete for every diagnostic comply keeps.
///
/// Anything else — truncated output, a changed envelope shape — still errors.
fn parse_json_bytes(
    stdout: &[u8],
    stderr: &[u8],
    remap: &FxHashMap<String, &'static RuleMeta>,
) -> Result<Vec<Diagnostic>> {
    let envelope: OxlintOutput = match serde_json::from_slice(stdout) {
        Ok(envelope) => envelope,
        Err(parse_err) => match serde_json::from_str(&escape_control_bytes(stdout)) {
            Ok(envelope) => envelope,
            Err(_) => {
                // The first error is the one that describes the real output;
                // the retry only ever fails for the same reason or worse.
                return Err(parse_err).with_context(|| {
                    format!(
                        "failed to parse oxlint JSON output. oxlint stderr: {}",
                        String::from_utf8_lossy(stderr)
                    )
                });
            }
        },
    };
    Ok(envelope
        .diagnostics
        .into_iter()
        .filter_map(|d| into_diagnostic(d, remap))
        .collect())
}

/// Rewrite the `U+0000`–`U+001F` bytes that sit *inside* JSON strings so the
/// envelope parses, leaving everything else byte-identical.
///
/// The replacement is a doubled backslash — the recovered message reads
/// `\u001b` as six printable characters. A plain JSON escape would decode back
/// to the control byte and put it in `OxlintDiag::message`, which comply prints
/// to the terminal and the delegated post-filters match on; source text is
/// attacker-controlled, so it must not reach either as a live escape sequence.
///
/// Bytes outside strings stay untouched: oxlint's envelope really does hold a
/// newline between the diagnostics array and the trailing metadata, and that
/// whitespace is legal JSON. Decoding is lossy, which also covers oxlint
/// stdout that is not valid UTF-8; multi-byte sequences are above `0x20` and
/// pass through whole.
fn escape_control_bytes(stdout: &[u8]) -> String {
    let text = String::from_utf8_lossy(stdout);
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    // True for exactly the one character following an unescaped backslash, so
    // a `\"` inside a string is not mistaken for the string's closing quote.
    let mut after_backslash = false;
    for ch in text.chars() {
        if after_backslash {
            after_backslash = false;
            out.push(ch);
            continue;
        }
        match ch {
            '\\' if in_string => {
                after_backslash = true;
                out.push(ch);
            }
            '"' => {
                in_string = !in_string;
                out.push(ch);
            }
            control if in_string && (control as u32) < 0x20 => {
                let _ = write!(out, "\\\\u{:04x}", control as u32);
            }
            other => out.push(other),
        }
    }
    out
}

/// Convert one oxlint diagnostic into our unified format, remapping the
/// rule_id + severity through the registry when a match exists.
///
/// Returns `None` for a diagnostic with no `code` — oxlint emits those for
/// parser/syntax errors, not lint-rule violations, so they are dropped. comply
/// routes `.js` files to oxlint's JavaScript parser; a `.js` file carrying
/// TypeScript type annotations (type-stripped JS, common in Vite projects)
/// fails that parse and yields a code-less error that is not a lint finding.
fn into_diagnostic(
    d: OxlintDiag,
    remap: &FxHashMap<String, &'static RuleMeta>,
) -> Option<Diagnostic> {
    let oxlint_code = d.code?;

    // no-dupe-else-if's last label is the dead branch.
    let anchor = if oxlint_code == "eslint(no-dupe-else-if)" {
        d.labels.last()
    } else {
        d.labels.first()
    };
    let (line, column) = anchor
        .map(|l| (l.span.line.max(1), l.span.column.max(1)))
        .unwrap_or((1, 1));

    let (rule_id, severity) = match remap.get(&oxlint_code) {
        Some(meta) => (std::borrow::Cow::Borrowed(meta.id), meta.severity),
        None => (std::borrow::Cow::Owned(oxlint_code), Severity::Error),
    };

    Some(Diagnostic {
        path: std::sync::Arc::from(std::path::PathBuf::from(d.filename).as_path()),
        line,
        column,
        rule_id,
        message: d.message,
        severity,
        span: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::toolchain::test_support::{canonical_tmp, write_executable};

    #[test]
    fn fallback_position_is_one_one_not_zero_zero() {
        let remap = FxHashMap::default();
        let json = br#"{ "diagnostics": [{"message": "X", "code": "eslint(no-debugger)", "severity": "error", "filename": "/tmp/x.ts", "labels": []}] }"#;
        let result = parse_json_bytes(json, b"", &remap).expect("must parse");
        assert_eq!(result[0].line, 1);
        assert_eq!(result[0].column, 1);
    }

    #[test]
    fn parser_error_without_code_is_dropped() {
        // oxlint emits a code-less diagnostic when a file fails to parse — e.g.
        // a `.js` file carrying TypeScript type annotations routed to oxlint's
        // JavaScript parser (issue #4930). It is not a lint finding, so it must
        // not surface as a diagnostic.
        let remap = FxHashMap::default();
        let json = br#"{ "diagnostics": [{"message": "Expected a semicolon or an implicit semicolon after a statement, but found none", "severity": "error", "filename": "/tmp/DOM.js", "labels": [{"span": {"line": 1, "column": 15}}]}] }"#;
        let result = parse_json_bytes(json, b"", &remap).expect("must parse");
        assert!(
            result.is_empty(),
            "code-less parser error must be dropped, got {result:?}"
        );
    }

    #[test]
    fn lint_finding_with_code_is_kept() {
        // A genuine oxlint lint finding carries a rule `code` and must still be
        // reported even when no remap entry matches (surfaced under its oxlint
        // code), so dropping parser errors does not silence real diagnostics.
        let remap = FxHashMap::default();
        let json = br#"{ "diagnostics": [{"message": "`debugger` statement is not allowed", "code": "eslint(no-debugger)", "severity": "error", "filename": "/tmp/app.js", "labels": [{"span": {"line": 2, "column": 1}}]}] }"#;
        let result = parse_json_bytes(json, b"", &remap).expect("must parse");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].rule_id.as_ref(), "eslint(no-debugger)");
        assert_eq!(result[0].line, 2);
    }

    #[test]
    fn empty_diagnostics_array_yields_empty_vec() {
        let remap = FxHashMap::default();
        let json = br#"{ "diagnostics": [] }"#;
        let result = parse_json_bytes(json, b"", &remap).expect("must parse");
        assert!(result.is_empty());
    }

    #[test]
    fn unparseable_output_errors() {
        // Truncated/corrupt oxlint output must surface as an error. `{ not json`
        // holds no control byte, so the escape retry rewrites nothing and cannot
        // turn this into a false recovery.
        let remap = FxHashMap::default();
        let result = parse_json_bytes(b"{ not json", b"some unrelated stderr", &remap);
        assert!(
            result.is_err(),
            "a parse failure must error"
        );
    }

    #[test]
    fn raw_control_byte_in_a_message_is_recovered_issue_8402() {
        // oxlint's json writer copies source text into `message` unescaped, so a
        // golden fixture whose bytes start with ESC (0x1B) makes the envelope
        // illegal JSON. Its batch-mates — up to 500 files — must survive it.
        let remap = FxHashMap::default();
        let json = b"{ \"diagnostics\": [{\"message\": \"Invalid Character `\x1b`\", \
            \"code\": \"eslint(no-control-regex)\", \"severity\": \"error\", \
            \"filename\": \"/tmp/ansi.ts\", \"labels\": [{\"span\": {\"line\": 4, \"column\": 2}}]}] }";
        let result = parse_json_bytes(json, b"", &remap).expect("control byte must be recovered");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].line, 4);
        assert_eq!(result[0].column, 2);
        // comply prints `message` to the terminal and the delegated post-filters
        // match on it, so a recovered control byte must arrive as printable text.
        assert!(
            !result[0].message.chars().any(char::is_control),
            "recovered message must stay printable, got {:?}",
            result[0].message
        );
    }

    #[test]
    fn structural_whitespace_survives_the_control_byte_rewrite() {
        // Real oxlint output puts a newline between diagnostics and before the
        // trailing metadata. That whitespace is outside any string and legal
        // JSON — escaping it would break the very retry it has to allow.
        let remap = FxHashMap::default();
        let json = b"{ \"diagnostics\": [{\"message\": \"esc \x1b here\", \
            \"code\": \"eslint(no-debugger)\", \"severity\": \"error\", \
            \"filename\": \"/tmp/x.ts\", \"labels\": [{\"span\": {\"line\": 1, \"column\": 1}}]}],\n\
            \"number_of_files\": 1 }";
        let result = parse_json_bytes(json, b"", &remap).expect("must parse");
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn escaped_quote_does_not_end_the_string_during_the_rewrite() {
        // A `\"` inside a message is not the closing quote. Reading it as one
        // would leave the rewrite outside string state at the control byte and
        // the retry would fail exactly like the first parse.
        let remap = FxHashMap::default();
        let json = b"{ \"diagnostics\": [{\"message\": \"says \\\" then \x1b\", \
            \"code\": \"eslint(no-debugger)\", \"severity\": \"error\", \
            \"filename\": \"/tmp/x.ts\", \"labels\": [{\"span\": {\"line\": 2, \"column\": 3}}]}] }";
        let result = parse_json_bytes(json, b"", &remap).expect("must parse");
        assert_eq!(result.len(), 1);
        assert!(
            result[0].message.contains('"'),
            "the quote is kept verbatim"
        );
        assert!(!result[0].message.chars().any(char::is_control));
    }

    #[test]
    fn diagnostic_message_containing_panic_word_still_parses() {
        // A real diagnostic whose message merely contains "panic" is valid JSON
        // and must parse normally — the degradation path is only taken when JSON
        // parsing itself fails on a Go panic.
        let remap = FxHashMap::default();
        let json = br#"{ "diagnostics": [{"message": "do not call process.exit on panic", "code": "eslint(no-process-exit)", "severity": "error", "filename": "/tmp/x.ts", "labels": [{"span": {"line": 3, "column": 1}}]}] }"#;
        let result = parse_json_bytes(json, b"", &remap).expect("must parse");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].line, 3);
    }

    /// One oxlint diagnostic per `(code, file)`, in oxlint's JSON envelope.
    fn oxlint_envelope(findings: &[(&str, &str)]) -> Vec<u8> {
        let diagnostics: Vec<serde_json::Value> = findings
            .iter()
            .map(|(code, filename)| {
                serde_json::json!({
                    "message": "finding",
                    "code": code,
                    "severity": "error",
                    "filename": filename,
                    "labels": [{"span": {"line": 6, "column": 1}}],
                })
            })
            .collect();
        serde_json::to_vec(&serde_json::json!({ "diagnostics": diagnostics }))
            .expect("serialize envelope")
    }

    fn parse_with_bindings(bindings: &[Binding], findings: &[(&str, &str)]) -> Vec<Diagnostic> {
        let remap = remap::build_table(bindings);
        parse_json_bytes(&oxlint_envelope(findings), b"", &remap).expect("must parse")
    }

    #[test]
    fn override_disables_a_delegated_tsgolint_rule_on_matching_files() {
        let diagnostics = parse_with_bindings(
            &crate::rules::collect_tsgolint_bindings(),
            &[
                ("typescript(no-floating-promises)", "src/shared/a.ts"),
                ("typescript(no-floating-promises)", "src/app/a.ts"),
            ],
        );
        assert!(
            diagnostics
                .iter()
                .all(|d| d.rule_id.as_ref() == "no-floating-promises"),
            "oxlint codes must map to the comply id, got {diagnostics:?}"
        );

        let dir = tempfile::TempDir::new().expect("temp dir");
        std::fs::write(
            dir.path().join("comply.toml"),
            "[overrides.\"src/shared/**\"]\ndisable = [\"no-floating-promises\"]\n",
        )
        .expect("write comply.toml");
        let config = crate::config::Config::load_from(dir.path()).expect("load comply.toml");
        let enabled: Vec<&Path> = diagnostics
            .iter()
            .filter(|d| config.is_rule_enabled(d.rule_id.as_ref(), d.path.as_ref()))
            .map(|d| d.path.as_ref())
            .collect();
        assert_eq!(enabled, [Path::new("src/app/a.ts")]);
    }

    #[test]
    fn delegated_post_filter_runs_on_a_real_oxlint_code() {
        let diagnostics = parse_with_bindings(
            &crate::rules::collect_tsgolint_bindings(),
            &[("typescript(await-thenable)", "src/foo.test.ts")],
        );
        let filters = crate::rules::collect_delegated_post_filters();
        let [diagnostic] = diagnostics.as_slice() else {
            panic!("expected one diagnostic, got {diagnostics:?}");
        };
        let filter_vec = filters
            .get(diagnostic.rule_id.as_ref())
            .expect("await-thenable has a post-filter");
        assert!(
            !filter_vec.iter().all(|f| f.keep(diagnostic, None)),
            "await-thenable in a test file must be dropped"
        );
    }

    #[test]
    fn jest_gate_runs_on_a_real_oxlint_code() {
        let diagnostics = parse_with_bindings(
            &crate::rules::collect_oxlint_bindings(),
            &[("jest(no-export)", "src/api/test-helpers/tx-test.ts")],
        );
        let [diagnostic] = diagnostics.as_slice() else {
            panic!("expected one diagnostic, got {diagnostics:?}");
        };
        assert_eq!(diagnostic.rule_id.as_ref(), "jest-no-export");
        assert!(!keep_delegated_diagnostic(
            diagnostic.rule_id.as_ref(),
            diagnostic.path.as_ref()
        ));
    }

    #[test]
    fn jest_diagnostics_dropped_on_non_test_files() {
        // The `tx-test.ts` wrapper helper and an ordinary source file are not
        // executed by the runner, so jest diagnostics on them are FPs.
        assert!(!keep_delegated_diagnostic(
            "jest-no-export",
            Path::new("src/api/test-helpers/tx-test.ts")
        ));
        assert!(!keep_delegated_diagnostic(
            "jest-consistent-test-it",
            Path::new("src/foo.ts")
        ));
    }

    #[test]
    fn jest_diagnostics_kept_on_real_test_files() {
        assert!(keep_delegated_diagnostic(
            "jest-no-export",
            Path::new("src/foo.test.ts")
        ));
        assert!(keep_delegated_diagnostic(
            "jest-consistent-test-it",
            Path::new("src/foo.spec.tsx")
        ));
    }

    #[test]
    fn non_jest_delegated_diagnostics_untouched_on_non_test_files() {
        assert!(keep_delegated_diagnostic(
            "no-floating-promises",
            Path::new("src/foo.ts")
        ));
    }

    #[test]
    fn drain_and_wait_does_not_deadlock_on_output_exceeding_pipe_buffer() {
        // A child that writes ~200 KiB — far past the ~64 KiB OS pipe buffer —
        // then exits 0. Without draining the pipes on threads, oxlint blocks on
        // write() and `wait_timeout` never sees it exit (issue: svix-webhooks
        // timed out at 45s despite finishing in <1s). It must complete, not
        // time out, and its full output must be captured.
        let child = Command::new("sh")
            .args([
                "-c",
                "i=0; while [ $i -lt 4000 ]; do printf '%050d\\n' $i; i=$((i + 1)); done",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sh");

        let output = drain_and_wait(child, Duration::from_secs(30))
            .expect("wait must not error")
            .expect("child must complete, not time out");

        assert!(output.status.success());
        assert!(
            output.stdout.len() > 200_000,
            "expected full output, got {} bytes",
            output.stdout.len()
        );
    }

    #[test]
    fn type_aware_files_exclude_plain_javascript() {
        let js = SourceFile {
            path: "fastify.js".into(),
            language: crate::files::Language::JavaScript,
        };
        let mjs = SourceFile {
            path: "plugin.mjs".into(),
            language: crate::files::Language::JavaScript,
        };
        let ts = SourceFile {
            path: "server.ts".into(),
            language: crate::files::Language::TypeScript,
        };
        let tsx = SourceFile {
            path: "view.tsx".into(),
            language: crate::files::Language::Tsx,
        };
        let files = [&js, &mjs, &ts, &tsx];

        let type_aware = type_aware_files(&files);

        assert_eq!(type_aware.len(), 2);
        assert!(
            type_aware
                .iter()
                .any(|file| file.path.ends_with("server.ts"))
        );
        assert!(
            type_aware
                .iter()
                .any(|file| file.path.ends_with("view.tsx"))
        );
    }

    #[test]
    fn es_module_files_respect_extensions_and_package_type() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("package.json"), r#"{"type":"module"}"#).unwrap();
        let module_js = SourceFile {
            path: dir.path().join("src").join("module.js"),
            language: crate::files::Language::JavaScript,
        };
        let mjs = SourceFile {
            path: dir.path().join("standalone.mjs"),
            language: crate::files::Language::JavaScript,
        };
        let cjs = SourceFile {
            path: dir.path().join("legacy.cjs"),
            language: crate::files::Language::JavaScript,
        };
        let outside_js = SourceFile {
            path: dir.path().with_file_name("outside.js"),
            language: crate::files::Language::JavaScript,
        };
        let project = crate::project::ProjectCtx::empty();
        let files = [&module_js, &mjs, &cjs, &outside_js];

        let esm = es_module_files(&files, &project);

        assert_eq!(esm.len(), 2);
        assert!(esm.iter().any(|file| file.path.ends_with("module.js")));
        assert!(esm.iter().any(|file| file.path.ends_with("standalone.mjs")));
    }

    /// Build a `ProjectCtx` over `files`, then run `keep_jest_no_export` on a
    /// synthetic `jest-no-export` diagnostic pointing at `target_rel`. Returns
    /// whether the diagnostic is kept (`true`) or dropped as a shared fixture.
    fn keep_jest_no_export_on_project(files: &[(&str, &str)], target_rel: &str) -> bool {
        use crate::config::Config;
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("package.json"), r#"{"name":"t"}"#).unwrap();
        let mut source_files: Vec<SourceFile> = Vec::new();
        for (rel, content) in files {
            let p = dir.path().join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&p, content).unwrap();
            let lang = crate::files::Language::from_path(&p).unwrap();
            source_files.push(SourceFile {
                path: p,
                language: lang,
            });
        }
        let refs: Vec<&SourceFile> = source_files.iter().collect();
        let project = ProjectCtx::load(&refs, &Config::default());

        let target = dir.path().join(target_rel);
        let diag = crate::diagnostic::Diagnostic {
            path: std::sync::Arc::from(target.as_path()),
            line: 11,
            column: 1,
            rule_id: std::borrow::Cow::Borrowed("jest-no-export"),
            message: "Do not export from a test file".into(),
            severity: crate::diagnostic::Severity::Error,
            span: None,
        };
        keep_jest_no_export(&diag, &project)
    }

    #[test]
    fn jest_no_export_dropped_when_fixture_imported_by_sibling_spec_issue_4941() {
        // node-redis: FUNCTION_LOAD.spec.ts both tests FUNCTION_LOAD AND exports
        // a shared fixture (MATH_FUNCTION) + helper (loadMathFunction) consumed by
        // sibling spec files. The export is intentional, not a leak.
        let provider = "import { it } from 'vitest';\n\
            export const MATH_FUNCTION = { name: 'math' };\n\
            export function loadMathFunction(c) { return c.load(MATH_FUNCTION); }\n\
            describe('FUNCTION_LOAD', () => { it('loads', () => {}); });\n";
        let consumer = "import { MATH_FUNCTION, loadMathFunction } from './FUNCTION_LOAD.spec';\n\
            describe('FCALL', () => { it('calls', () => { loadMathFunction(MATH_FUNCTION); }); });\n";
        assert!(
            !keep_jest_no_export_on_project(
                &[
                    ("FUNCTION_LOAD.spec.ts", provider),
                    ("FCALL.spec.ts", consumer),
                ],
                "FUNCTION_LOAD.spec.ts",
            ),
            "export consumed by a sibling spec file is a shared fixture, not a leak"
        );
    }

    #[test]
    fn jest_no_export_kept_when_export_unconsumed() {
        // A real test file that exports something no other test file imports: the
        // export is a genuine leak and must still be flagged.
        let leaky = "import { it } from 'vitest';\n\
            export const helper = 1;\n\
            describe('A', () => { it('works', () => {}); });\n";
        let unrelated = "import { it } from 'vitest';\n\
            describe('B', () => { it('works', () => {}); });\n";
        assert!(
            keep_jest_no_export_on_project(
                &[("A.spec.ts", leaky), ("B.spec.ts", unrelated)],
                "A.spec.ts",
            ),
            "export imported by no other test file is still a leak"
        );
    }

    #[test]
    fn jest_no_export_kept_when_consumer_is_not_a_test_file() {
        // A production module importing a test file's export is a separate problem
        // (no-test-imports-in-prod). It must NOT silence jest-no-export.
        let provider = "import { it } from 'vitest';\n\
            export const helper = 1;\n\
            describe('A', () => { it('works', () => {}); });\n";
        let prod = "import { helper } from './A.spec';\nexport const x = helper + 1;\n";
        assert!(
            keep_jest_no_export_on_project(
                &[("A.spec.ts", provider), ("prod.ts", prod)],
                "A.spec.ts",
            ),
            "a non-test consumer must not exempt the export"
        );
    }

    fn source_files_with_path_len(count: usize, path_len: usize) -> Vec<SourceFile> {
        (0..count)
            .map(|index| {
                let name = format!("/{index:07}");
                let padding = "a".repeat(path_len - name.len());
                SourceFile {
                    path: PathBuf::from(name + &padding),
                    language: crate::files::Language::TypeScript,
                }
            })
            .collect()
    }

    #[test]
    fn arg_batches_keep_a_large_scan_in_one_call_issue_8701() {
        let owned = source_files_with_path_len(1819, 100);
        let files: Vec<&SourceFile> = owned.iter().collect();

        let batches = arg_batches(&files);

        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 1819);
    }

    #[test]
    fn arg_batches_keep_a_deep_monorepo_in_one_type_aware_program() {
        let owned = source_files_with_path_len(6001, 80);
        let files: Vec<&SourceFile> = owned.iter().collect();

        assert_eq!(arg_batches(&files).len(), 1);
    }

    #[test]
    fn arg_batches_keep_an_absolute_path_scan_in_one_type_aware_program() {
        let owned = source_files_with_path_len(1852, 170);
        let files: Vec<&SourceFile> = owned.iter().collect();

        assert_eq!(arg_batches(&files).len(), 1);
    }

    #[test]
    fn arg_batches_count_the_argv_pointer_of_each_path() {
        // Path bytes and NULs fit the budget. The pointers do not.
        let path_len = 100;
        let count = ARGS_BYTES_MAX / (path_len + 1);
        let owned = source_files_with_path_len(count, path_len);
        let files: Vec<&SourceFile> = owned.iter().collect();

        assert_eq!(arg_batches(&files).len(), 2);
    }

    #[test]
    fn arg_batches_split_only_past_the_arg_budget_issue_8701() {
        // Each path costs `len + 1 + 8` ≈ ARGS_BYTES_MAX / 3: two fit, three do not.
        let owned = source_files_with_path_len(7, ARGS_BYTES_MAX / 3);
        let files: Vec<&SourceFile> = owned.iter().collect();

        let batches = arg_batches(&files);

        let sizes: Vec<usize> = batches.iter().map(|batch| batch.len()).collect();
        assert_eq!(sizes, [2, 2, 2, 1]);
        let rejoined: Vec<&SourceFile> = batches.concat();
        assert!(rejoined.iter().zip(&files).all(|(a, b)| a.path == b.path));
        assert_eq!(rejoined.len(), files.len());
    }

    #[test]
    fn a_batch_the_os_rejects_for_its_size_is_halved_until_it_fits() {
        let owned = source_files_with_path_len(5, 10);
        let files: Vec<&SourceFile> = owned.iter().collect();
        let calls = std::cell::RefCell::new(Vec::new());
        let lint_batch = |batch: &[&SourceFile]| -> Result<Vec<PathBuf>> {
            calls.borrow_mut().push(batch.len());
            if batch.len() > 2 {
                let e2big = std::io::Error::from(std::io::ErrorKind::ArgumentListTooLong);
                return Err(anyhow::Error::new(e2big).context("failed to invoke oxlint"));
            }
            Ok(batch.iter().map(|file| file.path.clone()).collect())
        };

        let linted = halve_past_arg_max(&files, &lint_batch).expect("halving recovers");

        let expected: Vec<PathBuf> = owned.iter().map(|file| file.path.clone()).collect();
        assert_eq!(linted, expected);
        assert_eq!(*calls.borrow(), [5, 3, 2, 1, 2]);
    }

    #[test]
    fn a_batch_failing_for_another_reason_is_not_retried() {
        let owned = source_files_with_path_len(4, 10);
        let files: Vec<&SourceFile> = owned.iter().collect();
        let calls = std::cell::Cell::new(0);
        let lint_batch = |_: &[&SourceFile]| -> Result<Vec<PathBuf>> {
            calls.set(calls.get() + 1);
            bail!("oxlint crashed")
        };

        assert!(halve_past_arg_max(&files, &lint_batch).is_err());
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn disabling_every_type_aware_rule_skips_the_type_aware_process() {
        let tsgolint_ids: String = crate::rules::collect_tsgolint_bindings()
            .iter()
            .map(|(_, meta, _)| format!("[rules.{}]\ndisabled = true\n", meta.id))
            .collect();
        let dir = tempfile::TempDir::new().expect("temp dir");
        std::fs::write(dir.path().join("comply.toml"), tsgolint_ids).expect("write comply.toml");
        let config = crate::config::Config::load_from(dir.path()).expect("load comply.toml");

        let groups = live_groups(&config, true);

        assert!(groups.type_aware.is_empty());
        assert!(!groups.standard.is_empty());
    }

    #[test]
    fn live_groups_run_type_aware_rules_only_with_tsrs() {
        let config = crate::config::Config::default();

        assert!(live_groups(&config, false).type_aware.is_empty());
        let with_tsrs = live_groups(&config, true);
        let ids: Vec<&str> = with_tsrs.type_aware.iter().map(|(_, m, _)| m.id).collect();
        assert!(ids.contains(&"no-floating-promises"));
        assert!(!ids.contains(&"explicit-function-return-type"));
    }

    #[test]
    fn oxlint_timeout_fails_the_scan_issue_8701() {
        let child = Command::new("sleep")
            .arg("5")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sleep");

        let err = drain_and_wait(child, Duration::from_millis(100))
            .expect("wait must not error")
            .ok_or_else(|| timeout_error(3))
            .expect_err("a timed-out call must fail, not return partial results");

        assert!(
            matches!(&err, ToolchainError::Unusable { what } if what.contains("on 3 file(s)")),
            "{err}"
        );
    }

    /// A `PATH` holding only a fake `oxlint` at `oxlint_version`.
    #[cfg(unix)]
    fn path_env(root: &Path, oxlint_version: &str) -> std::ffi::OsString {
        let oxlint_dir = root.join("oxlint-bin");
        write_executable(
            &oxlint_dir.join("oxlint"),
            &format!("echo 'Version: {oxlint_version}'"),
        );
        oxlint_dir.into_os_string()
    }

    #[cfg(unix)]
    #[test]
    fn outdated_oxlint_stops_with_its_path() {
        let (_tmp, tmp) = canonical_tmp();
        let path = path_env(&tmp, "1.80.0");

        let err = check(Some(&path)).expect_err("outdated oxlint stops");

        assert!(matches!(err, ToolchainError::Outdated { .. }), "{err}");
        assert_eq!(
            err.to_string(),
            format!(
                "oxlint 1.80.0 at {} is too old (need >= 1.92). Install: npm install -g oxlint",
                tmp.join("oxlint-bin/oxlint").display()
            )
        );
    }

    #[test]
    fn missing_oxlint_hint_installs_oxlint_only() {
        let err = check(Some(OsStr::new(""))).expect_err("oxlint missing");

        assert!(
            matches!(&err, ToolchainError::Missing { install_cmd, .. }
                if install_cmd == "npm install -g oxlint"),
            "{err:?}"
        );
    }
}
