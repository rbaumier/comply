//! Type-aware analysis phase.
//!
//! Runs comply's custom type-aware rules (`Backend::TypeAware`) that need a
//! resolved TypeScript program — type queries, structural comparison — which
//! no in-process tree-sitter pass can answer. comply drives a TypeScript
//! checker (typescript-go) through a Node sidecar: it sends
//! the tsconfig + file list + enabled rule ids, the sidecar builds the program once and
//! returns the violations as JSON.
//!
//! The checker is the build comply pins, checked by hash.
//! Neither the project nor the machine picks it.
//!
//! Invoked when at least one rule needing that program is still enabled for
//! the project (`main::type_aware_rules_active`). Building the program
//! dominates the run, so a project that disables them all skips the phase
//! entirely and keeps the AstCheck-only budget.
//!
//! Every failure is a hard `ToolchainError`, with its remedy.
//! A skipped phase would read as checked code.
//! The failures:
//! - No usable node.
//! - A pinned tool failing its hash.
//! - The checker API or program snapshot failing.
//! - No `tsconfig.json` above the TypeScript files.
//! - A file no program holds.
//! - A sidecar that hangs past its ceiling.
//!
//! JavaScript alone is no failure.
//! It carries no type annotation to analyze.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::config::Config;
use crate::diagnostic::Diagnostic;
use crate::files::SourceFile;
use crate::toolchain::ToolchainError;

/// The sidecar is embedded so the binary is self-contained; it's written to a
/// private temp directory per run and executed with `node`.
const SIDECAR_SRC: &str = include_str!("sidecar.mjs");

/// Generous ceiling — type-aware analysis builds the full TS program, which is
/// the expensive part. Anything past this is treated as a hang, not a result.
const SIDECAR_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
struct SidecarResponse {
    diagnostics: Vec<SidecarDiag>,
    #[serde(default)]
    error: Option<String>,
    /// The files `error` is about: unplaced or unreadable ones.
    #[serde(default)]
    files: Vec<String>,
}

/// The sidecar `error` for files it placed in no program.
const UNPLACED: &str = "unplaced";

/// How many such files a refusal names.
const QUOTED_UNPLACED: usize = 20;

#[derive(Deserialize)]
struct SidecarDiag {
    file: String,
    line: usize,
    column: usize,
    rule: String,
    message: String,
}

/// Run the enabled custom type-aware rules over `files`.
#[must_use = "diagnostics from the type-aware sidecar must be reported"]
pub fn lint_files(files: &[&SourceFile], config: &Config) -> Result<Vec<Diagnostic>> {
    if files.is_empty() {
        return Ok(vec![]);
    }

    // A rule runs when it's enabled for at least one file; per-file / per-glob
    // disables are applied later by `apply_config_filters`.
    let metas = crate::rules::collect_type_aware_bindings();
    let enabled: Vec<&'static crate::rules::meta::RuleMeta> = metas
        .into_iter()
        .filter(|m| files.iter().any(|f| config.is_rule_enabled(m.id, &f.path)))
        .collect();
    if enabled.is_empty() {
        return Ok(vec![]);
    }

    let tools = crate::oxlint::pinned::tools(files)?;

    let Some(tsconfig) = find_tsconfig(files) else {
        // JavaScript alone gives these rules nothing to check.
        // The TS-family grouping only brought it here.
        if files
            .iter()
            .all(|f| crate::files::is_javascript_source(&f.path))
        {
            return Ok(vec![]);
        }
        no_tsconfig(files, &enabled)?;
        return Ok(vec![]);
    };
    let project_dir = tsconfig
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    // The sidecar identifies files by their canonical path; keep a map back to
    // the path comply discovered so reported diagnostics match the rest of the
    // run (config filtering, diff-only normalization all key on that path).
    let mut canon_to_orig: rustc_hash::FxHashMap<String, PathBuf> =
        rustc_hash::FxHashMap::default();
    let mut abs_files: Vec<String> = Vec::with_capacity(files.len());
    for f in files {
        if let Ok(canon) = std::fs::canonicalize(&f.path) {
            let canon = canon.to_string_lossy().into_owned();
            canon_to_orig.insert(canon.clone(), f.path.clone());
            abs_files.push(canon);
        }
    }
    let rule_ids: Vec<&str> = enabled.iter().map(|m| m.id).collect();
    // Thresholds the sidecar needs, resolved from the authoritative TOML so the
    // single source of truth stays Rust-side. These rules are TS-family, so the
    // language-keyed lookup uses TypeScript.
    let min_dup_properties = config.threshold(
        "no-duplicate-type-definition",
        "min_properties",
        crate::files::Language::TypeScript,
    );
    let mut request = serde_json::json!({
        "tsconfig": tsconfig.to_string_lossy(),
        "files": abs_files,
        "rules": rule_ids,
        "config": { "no-duplicate-type-definition": { "min_properties": min_dup_properties } },
    });
    for (key, path) in tools.typescript_go() {
        request[key] = serde_json::Value::String(path.to_string_lossy().into_owned());
    }

    let checked: Vec<String> = files.iter().map(|f| f.path.display().to_string()).collect();
    let response = run_sidecar(tools.node(), &project_dir, &request.to_string(), &checked)?;

    match response.error.as_deref() {
        Some(UNPLACED) => return Err(unplaced_error(&response.files, &canon_to_orig).into()),
        Some(err) => {
            let files = original_paths(&response.files, &canon_to_orig);
            return Err(sidecar_error(err, files).into());
        }
        None => {}
    }

    Ok(map_diagnostics(
        response.diagnostics,
        &enabled,
        &canon_to_orig,
    ))
}

/// The rule ids the refusal names before a count.
const QUOTED_RULES: usize = 5;

/// Refuse `files`: no `tsconfig.json` above them builds a program.
/// Only TypeScript is named; JavaScript has no types to check.
/// The rules in `enabled` did not run on them.
fn no_tsconfig(
    files: &[&SourceFile],
    enabled: &[&'static crate::rules::meta::RuleMeta],
) -> Result<()> {
    let typescript: Vec<&SourceFile> = files
        .iter()
        .copied()
        .filter(|file| !crate::files::is_javascript_source(&file.path))
        .collect();
    let named: Vec<&str> = enabled.iter().take(QUOTED_RULES).map(|m| m.id).collect();
    let hidden = enabled.len().saturating_sub(named.len());
    let rest = if hidden > 0 {
        format!(", and {hidden} more")
    } else {
        String::new()
    };
    let why = format!(
        "There is no tsconfig.json above them, so the {} type-aware rule(s) \
         had no TypeScript program to run on ({}{rest}). Turn those rules off \
         with `disabled = true` under `[rules.<id>]` in comply.toml, add a tsconfig.json \
         above them, or list them in .complyignore to leave them out of the scope",
        enabled.len(),
        named.join(", ")
    );
    crate::toolchain::report_unanalyzed(&why, &typescript, crate::toolchain::Unanalyzed::Refuse)
}

/// The nearest `tsconfig.json` above the first file that has one.
/// The sidecar places the other files itself.
/// `walk_up_finding` yields the directory, so the filename is appended.
fn find_tsconfig(files: &[&SourceFile]) -> Option<PathBuf> {
    files.iter().find_map(|file| {
        let start = std::fs::canonicalize(&file.path)
            .ok()?
            .parent()?
            .to_path_buf();
        let dir = crate::project::walk_up_finding(&start, "tsconfig.json")?;
        Some(dir.join("tsconfig.json"))
    })
}

/// Run the sidecar on `request` and parse its JSON response.
/// A sidecar that never answers is an error naming `checked`.
/// The rules it was asked to run did not run.
fn run_sidecar(
    node: Command,
    project_dir: &Path,
    request: &str,
    checked: &[String],
) -> Result<SidecarResponse> {
    run_sidecar_within(node, project_dir, request, checked, SIDECAR_TIMEOUT)
}

/// `run_sidecar` with its ceiling as a parameter.
/// A test cannot wait the real one.
fn run_sidecar_within(
    mut node: Command,
    project_dir: &Path,
    request: &str,
    checked: &[String],
    timeout: Duration,
) -> Result<SidecarResponse> {
    // Declared first, so dropped after the script inside.
    let dir = private_dir().context("failed to create the sidecar directory")?;
    let mut script = tempfile::Builder::new()
        .suffix(".mjs")
        .tempfile_in(dir.path())
        .context("failed to create the sidecar script")?;
    script
        .write_all(SIDECAR_SRC.as_bytes())
        .and_then(|()| script.flush())
        .context("failed to write the sidecar script")?;

    node.arg(script.path()).current_dir(project_dir);
    let Some(output) = crate::runner_helpers::run_capped(
        &mut node,
        Some(request.as_bytes().to_vec()),
        timeout,
        "node for the type-aware sidecar",
        crate::runner_helpers::OUTPUT_BYTES,
    )?
    else {
        return Err(ToolchainError::Unusable {
            what: format!(
                "the type-aware sidecar did not answer within {}s and was killed, so no \
                 type-aware rule ran on {}. A loaded machine or a huge generated file is the \
                 usual cause: {}",
                timeout.as_secs(),
                quoted_files(checked.to_vec()),
                crate::oxlint::TYPED_BUDGET_REMEDY
            ),
        }
        .into());
    };

    if !output.status.success() {
        return Err(ToolchainError::Unusable {
            what: format!(
                "the type-aware sidecar ended with {}, so no type-aware rule ran on {}. sidecar \
                 stderr: {}",
                output.status,
                quoted_files(checked.to_vec()),
                crate::runner_helpers::excerpt(&output.stderr)
            ),
        }
        .into());
    }
    let response: SidecarResponse = serde_json::from_slice(&output.stdout).with_context(|| {
        let stderr = crate::runner_helpers::excerpt(&output.stderr);
        format!("failed to parse type-aware sidecar output. sidecar stderr: {stderr}")
    })?;
    Ok(response)
}

/// The hard error for a sidecar-reported failure.
/// It covers `api-init-failed: …`, `snapshot-failed: …` and `read-failed: …`.
/// No install command fixes them, so none is named.
/// The `files` at fault are named.
fn sidecar_error(err: &str, files: Vec<String>) -> ToolchainError {
    let on = if files.is_empty() {
        String::new()
    } else {
        format!(" on {}", quoted_files(files))
    };
    ToolchainError::Unusable {
        what: format!(
            "the type-aware sidecar failed ({}){on}, so no type-aware rule ran — fix the \
             TypeScript toolchain in this project, or rerun if a file changed meanwhile",
            crate::output::one_line(err)
        ),
    }
}

/// The refusal for `files`, which no TypeScript program holds.
/// Each is named by the path comply discovered.
fn unplaced_error(
    files: &[String],
    canon_to_orig: &rustc_hash::FxHashMap<String, PathBuf>,
) -> ToolchainError {
    let paths = original_paths(files, canon_to_orig);
    ToolchainError::Unusable {
        what: format!(
            "type-aware analysis found no TypeScript program for {}: no tsconfig.json \
             includes it, directly or through `references`, and none sits above it — add it \
             to a tsconfig.json",
            quoted_files(paths)
        ),
    }
}

/// The discovered paths of the sidecar's canonical `files`.
fn original_paths(
    files: &[String],
    canon_to_orig: &rustc_hash::FxHashMap<String, PathBuf>,
) -> Vec<String> {
    files
        .iter()
        .map(|file| {
            canon_to_orig
                .get(file)
                .map_or_else(|| file.clone(), |path| path.display().to_string())
        })
        .collect()
}

/// `paths`, sorted, the first [`QUOTED_UNPLACED`] named.
fn quoted_files(mut paths: Vec<String>) -> String {
    paths.sort();
    let more = paths.len().saturating_sub(QUOTED_UNPLACED);
    paths.truncate(QUOTED_UNPLACED);
    let tail = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    let named: Vec<String> = paths
        .iter()
        .map(|path| crate::output::one_line(path).into_owned())
        .collect();
    format!("{}{tail}", named.join(", "))
}

/// Map sidecar diagnostics into comply diagnostics at the rule's severity,
/// ignoring any unknown rule id.
fn map_diagnostics(
    diags: Vec<SidecarDiag>,
    enabled: &[&'static crate::rules::meta::RuleMeta],
    canon_to_orig: &rustc_hash::FxHashMap<String, PathBuf>,
) -> Vec<Diagnostic> {
    diags
        .into_iter()
        .filter_map(|d| {
            let meta = enabled.iter().find(|m| m.id == d.rule)?;
            let severity = meta.severity;
            let path = canon_to_orig
                .get(&d.file)
                .cloned()
                .unwrap_or_else(|| PathBuf::from(&d.file));
            Some(Diagnostic {
                path: std::sync::Arc::from(path.as_path()),
                line: d.line.max(1),
                column: d.column.max(1),
                rule_id: std::borrow::Cow::Borrowed(meta.id),
                message: d.message,
                severity,
                span: None,
            })
        })
        .collect()
}

/// A fresh directory with a random name, for the sidecar.
/// Only its owner can enter it.
/// So nobody can plant or swap the script.
fn private_dir() -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("comply-typeaware-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostic::Severity;
    use crate::rules::meta::RuleMeta;

    const REDUNDANT_NULLISH: &str = "no-redundant-nullish-coalescing-null";

    fn meta() -> &'static RuleMeta {
        Box::leak(Box::new(RuleMeta {
            id: REDUNDANT_NULLISH,
            description: "d",
            remediation: "r",
            severity: Severity::Error,
            doc_url: None,
            categories: &["typescript", "type-aware"],
            skip_in_test_dir: false,
            skip_in_relaxed_dir: false,
        }))
    }

    // A directory named `tsconfig.json` is no project config.
    #[test]
    fn find_tsconfig_skips_a_directory_named_tsconfig() {
        let dir = tempfile::TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        crate::files::git_init(&repo);
        std::fs::write(repo.join("tsconfig.json"), "{}").unwrap();
        std::fs::create_dir_all(repo.join("src/tsconfig.json")).unwrap();
        let path = repo.join("src/a.ts");
        std::fs::write(&path, "export const A = 1;\n").unwrap();
        let file = SourceFile {
            path,
            language: crate::files::Language::TypeScript,
        };
        let found = find_tsconfig(&[&file]).expect("the root tsconfig");
        let root = std::fs::canonicalize(&repo).unwrap();
        assert_eq!(found, root.join("tsconfig.json"));
    }

    #[test]
    fn map_diagnostics_remaps_canonical_path_to_discovered() {
        let m = meta();
        let mut canon = rustc_hash::FxHashMap::default();
        canon.insert(
            "/private/tmp/proj/src/a.ts".to_string(),
            PathBuf::from("/tmp/proj/src/a.ts"),
        );
        let diags = vec![SidecarDiag {
            file: "/private/tmp/proj/src/a.ts".to_string(),
            line: 6,
            column: 19,
            rule: REDUNDANT_NULLISH.to_string(),
            message: "msg".to_string(),
        }];
        let out = map_diagnostics(diags, &[m], &canon);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].path.to_string_lossy(), "/tmp/proj/src/a.ts");
        assert_eq!(out[0].line, 6);
        assert_eq!(out[0].column, 19);
        assert_eq!(out[0].rule_id, REDUNDANT_NULLISH);
    }

    #[test]
    fn map_diagnostics_drops_unknown_rule_ids() {
        let m = meta();
        let canon = rustc_hash::FxHashMap::default();
        let diags = vec![SidecarDiag {
            file: "/tmp/x.ts".to_string(),
            line: 1,
            column: 1,
            rule: "some-other-rule".to_string(),
            message: "msg".to_string(),
        }];
        let out = map_diagnostics(diags, &[m], &canon);
        assert!(out.is_empty(), "unknown rule ids must be ignored");
    }

    #[test]
    fn map_diagnostics_falls_back_to_reported_path_when_unmapped() {
        let m = meta();
        let canon = rustc_hash::FxHashMap::default();
        let diags = vec![SidecarDiag {
            file: "/abs/unmapped.ts".to_string(),
            line: 2,
            column: 3,
            rule: REDUNDANT_NULLISH.to_string(),
            message: "msg".to_string(),
        }];
        let out = map_diagnostics(diags, &[m], &canon);
        assert_eq!(out[0].path.to_string_lossy(), "/abs/unmapped.ts");
    }

    // An unplaced file is refused under its discovered path.
    #[test]
    fn unplaced_files_are_refused_by_their_discovered_path() {
        let mut canon = rustc_hash::FxHashMap::default();
        canon.insert(
            "/private/tmp/p/y.ts".to_string(),
            PathBuf::from("/tmp/p/y.ts"),
        );
        let err = unplaced_error(&["/private/tmp/p/y.ts".to_string()], &canon);
        assert!(matches!(err, ToolchainError::Unusable { .. }), "{err:?}");
        assert!(err.to_string().contains("for /tmp/p/y.ts:"), "{err}");
    }

    // The refusal names at most `QUOTED_UNPLACED` files.
    #[test]
    fn an_unplaced_refusal_counts_the_files_it_does_not_name() {
        let files: Vec<String> = (0..=QUOTED_UNPLACED)
            .map(|n| format!("/p/{n:02}.ts"))
            .collect();
        let msg = unplaced_error(&files, &rustc_hash::FxHashMap::default()).to_string();
        assert!(msg.contains("/p/19.ts and 1 more:"), "{msg}");
        assert!(!msg.contains("/p/20.ts"), "{msg}");
    }

    // An api-init / snapshot cause is a hard error too, but no single command
    // fixes it: it preserves the underlying cause and points at the toolchain.
    #[test]
    fn sidecar_error_api_init_preserves_cause() {
        let err = sidecar_error("api-init-failed: boom", Vec::new());
        assert!(matches!(err, ToolchainError::Unusable { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("api-init-failed: boom"), "{msg}");
        assert!(msg.contains("toolchain"), "{msg}");
    }

    /// A project, and a typescript-go API that never returns.
    fn hung_project() -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        let package = dir.path().join("api");
        std::fs::create_dir_all(&package).unwrap();
        // The constructor blocks its thread for good.
        let sync = "export const TypeFlags = {};\nexport class API {\n  \
             constructor() { Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0); }\n}\n";
        std::fs::write(package.join("sync.mjs"), sync).unwrap();
        let ast = "export const SyntaxKind = {};\nexport const computeLineStarts = () => [0];\n\
             export const getTokenPosOfNode = () => 0;\n";
        std::fs::write(package.join("ast.mjs"), ast).unwrap();
        std::fs::write(dir.path().join("tsconfig.json"), "{}\n").unwrap();
        std::fs::write(dir.path().join("a.ts"), "export const A = 1;\n").unwrap();
        dir
    }

    /// The request on `a.ts` of a `hung_project`.
    fn hung_request(dir: &Path) -> String {
        serde_json::json!({
            "tsconfig": dir.join("tsconfig.json").to_string_lossy(),
            "files": [dir.join("a.ts").to_string_lossy()],
            "rules": [REDUNDANT_NULLISH],
            "config": { "no-duplicate-type-definition": { "min_properties": 3 } },
            "api": dir.join("api/sync.mjs").to_string_lossy(),
            "ast": dir.join("api/ast.mjs").to_string_lossy(),
            "tsgo": dir.join("api/tsgo").to_string_lossy(),
        })
        .to_string()
    }

    // The script name was once fixed, in a shared directory.
    // A link or a file planted there stays untouched.
    #[cfg(unix)]
    #[test]
    fn a_script_planted_at_the_old_name_is_neither_followed_nor_run() {
        let dir = hung_project();
        let request = hung_request(dir.path());
        let ceiling = Duration::from_secs(1);
        let old_name = format!("comply-typeaware-{}.mjs", std::process::id());
        let planted = std::env::temp_dir().join(old_name);
        let marker = dir.path().join("ran");
        let marker_text = serde_json::to_string(&marker.to_string_lossy()).unwrap();
        let script = format!(
            "import {{ writeFileSync }} from \"node:fs\";\nwriteFileSync({marker_text}, \"ran\");\n"
        );
        let victim = dir.path().join("victim.mjs");
        std::fs::write(&victim, &script).unwrap();

        std::os::unix::fs::symlink(&victim, &planted).unwrap();
        let linked = run_sidecar_within(Command::new("node"), dir.path(), &request, &[], ceiling);
        let is_link_kept = planted.is_symlink();
        std::fs::remove_file(&planted).ok();
        std::fs::write(&planted, &script).unwrap();
        let filed = run_sidecar_within(Command::new("node"), dir.path(), &request, &[], ceiling);
        let planted_text = std::fs::read_to_string(&planted).ok();
        std::fs::remove_file(&planted).ok();

        assert!(is_link_kept, "the planted link was removed");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), script);
        assert_eq!(planted_text.as_deref(), Some(script.as_str()));
        assert!(!marker.exists(), "the planted script ran");
        for run in [linked, filed] {
            let Err(error) = run else {
                panic!("a sidecar that never answered passed");
            };
            let message = error.to_string();
            assert!(message.contains("did not answer within 1s"), "{message}");
        }
    }

    #[test]
    fn a_sidecar_past_its_ceiling_is_refused_with_its_remedy() {
        let dir = hung_project();
        let request = hung_request(dir.path());
        let ceiling = Duration::from_secs(2);
        let checked = ["b.ts".to_owned(), "a.ts".to_owned()];
        let Err(error) = run_sidecar_within(
            Command::new("node"),
            dir.path(),
            &request,
            &checked,
            ceiling,
        ) else {
            panic!("a sidecar that never answered passed");
        };
        let message = error.to_string();
        assert!(message.contains("did not answer within 2s"), "{message}");
        assert!(message.contains("rule ran on a.ts, b.ts."), "{message}");
        assert!(message.contains("rerun once the load drops"), "{message}");
        assert!(message.contains(".complyignore"), "{message}");
        assert!(message.contains("`exclude`"), "{message}");
    }

    /// The custom type-aware rules are registered with `Backend::TypeAware` so
    /// they surface in `comply list`/`catalog` and feed the sidecar phase.
    #[test]
    fn custom_type_aware_rules_are_registered() {
        let metas = crate::rules::collect_type_aware_bindings();
        for id in [
            REDUNDANT_NULLISH,
            "no-duplicate-type-definition",
            "ts-no-in-operator",
            "ts-no-typeof-operator",
        ] {
            assert!(
                metas.iter().any(|m| m.id == id),
                "expected {id} among type-aware bindings"
            );
        }
    }
}
