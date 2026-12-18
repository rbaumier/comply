//! Type-aware analysis phase.
//!
//! Runs comply's custom type-aware rules (`Backend::TypeAware`) that need a
//! resolved TypeScript program — type queries, structural comparison — which
//! no in-process tree-sitter pass can answer. comply drives a TypeScript
//! checker (typescript-go, from `typescript` >= 7, its side-by-side alias
//! `@typescript/native`, or else `@typescript/native-preview`) through a Node sidecar: it sends
//! the tsconfig + file list + enabled rule ids, the sidecar builds the program once and
//! returns the violations as JSON.
//!
//! Invoked when at least one rule needing that program is still enabled for
//! the project (`main::type_aware_rules_active`). Building the program
//! dominates the run, so a project that disables them all skips the phase
//! entirely and keeps the AstCheck-only budget.
//!
//! Failure handling splits by cause, because silently skipping the phase makes
//! a clean exit indistinguishable from "the toolchain wasn't there". A
//! *toolchain* failure — `node` absent, none of `typescript` >= 7,
//! `@typescript/native` or `@typescript/native-preview` resolvable, the checker API failing to
//! initialize, or the program snapshot failing — is a hard `ToolchainError`:
//! non-zero exit, and the remedy comply knows. A sidecar timeout fails the run
//! the same way. Only a missing tsconfig stays graceful.
//! It prints a one-line stderr notice and no diagnostics.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;
use wait_timeout::ChildExt;

use crate::config::Config;
use crate::diagnostic::Diagnostic;
use crate::files::SourceFile;
use crate::toolchain::ToolchainError;

/// The sidecar is embedded so the binary is self-contained; it's written to a
/// temp file per run and executed with `node`.
const SIDECAR_SRC: &str = include_str!("sidecar.mjs");

/// Generous ceiling — type-aware analysis builds the full TS program, which is
/// the expensive part. Anything past this is treated as a hang, not a result.
const SIDECAR_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
struct SidecarResponse {
    diagnostics: Vec<SidecarDiag>,
    #[serde(default)]
    error: Option<String>,
}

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

    if !node_available() {
        return Err(ToolchainError::Unusable {
            what: "type-aware analysis needs Node.js on PATH to run the type-aware sidecar, but \
                   `node` was not found — install Node.js"
                .to_owned(),
        }
        .into());
    }

    let Some(tsconfig) = find_tsconfig(files) else {
        eprintln!("comply: no tsconfig.json found — skipping type-aware rules.");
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
    let request = serde_json::json!({
        "tsconfig": tsconfig.to_string_lossy(),
        "files": abs_files,
        "rules": rule_ids,
        "config": { "no-duplicate-type-definition": { "min_properties": min_dup_properties } },
    })
    .to_string();

    let response = run_sidecar(&project_dir, &request)?;

    if let Some(err) = response.error.as_deref() {
        return Err(sidecar_error(err).into());
    }

    Ok(map_diagnostics(
        response.diagnostics,
        &enabled,
        &canon_to_orig,
    ))
}

/// Whether `node` is on PATH. Cached for the process lifetime.
fn node_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Command::new("node")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

/// Path to the nearest `tsconfig.json` walking up from the first file's
/// directory. `walk_up_finding` yields the containing directory, so the
/// filename is appended.
fn find_tsconfig(files: &[&SourceFile]) -> Option<PathBuf> {
    let first = files.first()?;
    let start = std::fs::canonicalize(&first.path)
        .ok()?
        .parent()?
        .to_path_buf();
    let dir = crate::project::walk_up_finding(&start, "tsconfig.json")?;
    Some(dir.join("tsconfig.json"))
}

/// Write the sidecar to a temp file, run it with the request on stdin, and
/// parse its JSON response.
fn run_sidecar(project_dir: &Path, request: &str) -> Result<SidecarResponse> {
    let sidecar_path =
        std::env::temp_dir().join(format!("comply-typeaware-{}.mjs", std::process::id()));
    std::fs::write(&sidecar_path, SIDECAR_SRC)
        .with_context(|| format!("failed to write sidecar to {}", sidecar_path.display()))?;
    let _cleanup = TempFile(&sidecar_path);

    let mut command = Command::new("node");
    crate::toolchain::tune_go_type_checker(&mut command);
    let mut child = command
        .arg(&sidecar_path)
        .current_dir(project_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn node for the type-aware sidecar")?;

    // A response can outgrow the pipe buffer.
    // Draining it only after the wait deadlocks.
    let mut out_pipe = child.stdout.take().context("sidecar stdout unavailable")?;
    let mut err_pipe = child.stderr.take().context("sidecar stderr unavailable")?;
    let out_reader = std::thread::spawn(move || {
        let mut buf = String::new();
        out_pipe.read_to_string(&mut buf).map(|_| buf)
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = err_pipe.read_to_string(&mut buf);
        buf
    });

    child
        .stdin
        .take()
        .context("sidecar stdin unavailable")?
        .write_all(request.as_bytes())
        .context("failed to send request to the type-aware sidecar")?;

    wait_for_sidecar(&mut child, SIDECAR_TIMEOUT)?;

    let stdout = out_reader
        .join()
        .map_err(|_| anyhow::anyhow!("the type-aware sidecar output reader panicked"))?
        .context("failed to read sidecar output")?;

    let response: SidecarResponse = serde_json::from_str(&stdout).with_context(|| {
        let stderr = err_reader.join().unwrap_or_default();
        format!("failed to parse type-aware sidecar output. sidecar stderr: {stderr}")
    })?;
    Ok(response)
}

/// Wait up to `timeout` for the sidecar. A timeout kills it.
fn wait_for_sidecar(child: &mut Child, timeout: Duration) -> Result<()> {
    if child
        .wait_timeout(timeout)
        .context("failed to wait for the type-aware sidecar")?
        .is_some()
    {
        return Ok(());
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(ToolchainError::Unusable {
        what: format!(
            "the type-aware sidecar timed out after {}s; re-run with a higher --jobs or on fewer files",
            timeout.as_secs()
        ),
    }
    .into())
}

/// Build the hard error for a sidecar-reported environment-config failure. The
/// sidecar only reports `error` for `package-not-found`, `package-outdated: …`,
/// `api-init-failed: …`, and `snapshot-failed: …` — all toolchain gaps that must fail loud so a clean
/// exit is never confused with type-aware not having run. A missing package has
/// one install command; an API that refuses to start does not.
fn sidecar_error(err: &str) -> ToolchainError {
    if err == "package-not-found" {
        ToolchainError::Missing {
            what: "type-aware analysis needs the typescript-go API, but \
                   none of typescript >= 7, @typescript/native or \
                   @typescript/native-preview could be resolved from the project"
                .to_owned(),
            install_cmd: "npm install --save-dev typescript@^7".to_owned(),
        }
    } else {
        ToolchainError::Unusable {
            what: format!(
                "the type-aware sidecar failed to initialize the TypeScript program ({err}) — fix \
                 the TypeScript toolchain in this project"
            ),
        }
    }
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

/// Removes the temp sidecar file on drop (best-effort).
struct TempFile<'a>(&'a Path);

impl Drop for TempFile<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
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

    // ── fail-loud sidecar errors (#5941, #8109) ─────────────────────────────

    // A `package-not-found` cause is a hard error carrying the exact install
    // command, so `main` renders an instruction rather than a crash banner.
    #[test]
    fn sidecar_error_package_not_found_is_installable() {
        let err = sidecar_error("package-not-found");
        assert!(
            matches!(&err, ToolchainError::Missing { install_cmd, .. }
                if install_cmd == "npm install --save-dev typescript@^7"),
            "{err:?}"
        );
        assert!(
            err.to_string()
                .starts_with("type-aware analysis needs the typescript-go API"),
            "{err}"
        );
        assert!(err.to_string().contains("@typescript/native or"), "{err}");
    }

    // An api-init / snapshot cause is a hard error too, but no single command
    // fixes it: it preserves the underlying cause and points at the toolchain.
    #[test]
    fn sidecar_error_api_init_preserves_cause() {
        let err = sidecar_error("api-init-failed: boom");
        assert!(matches!(err, ToolchainError::Unusable { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("api-init-failed: boom"), "{msg}");
        assert!(msg.contains("toolchain"), "{msg}");
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_timeout_fails_the_scan_issue_8702() {
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        let err = wait_for_sidecar(&mut child, Duration::from_millis(100)).unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<ToolchainError>(),
                Some(ToolchainError::Unusable { .. })
            ),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("timed out") && msg.contains("--jobs"), "{msg}");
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
