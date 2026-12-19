//! Type-aware analysis phase.
//!
//! Runs comply's custom type-aware rules (`Backend::TypeAware`) that need a
//! resolved TypeScript program — type queries, structural comparison — which
//! no in-process tree-sitter pass can answer.
//! comply drives a TypeScript 7 checker through a Node sidecar.
//! It is tsrs >= 7.1 when that backs oxlint's `tsrs-lint`.
//! Else it is typescript-go: `typescript` >= 7, then `@typescript/native`,
//! then `@typescript/native-preview`.
//! comply sends the files grouped by nearest tsconfig.
//! It adds the project-reference graph and the enabled rule ids.
//! The program of the config listing a file checks it.
//! It opens a program only when a file needs it.
//! It returns the violations as JSON.
//!
//! Invoked when at least one rule needing that program is still enabled for
//! the project (`main::type_aware_rules_active`). Building the program
//! dominates the run, so a project that disables them all skips the phase
//! entirely and keeps the AstCheck-only budget.
//!
//! Failure handling splits by cause, because silently skipping the phase makes
//! a clean exit indistinguishable from "the toolchain wasn't there". A
//! *toolchain* failure — `node` absent, neither tsrs nor any of `typescript` >= 7,
//! `@typescript/native` or `@typescript/native-preview` resolvable, the checker API failing to
//! initialize, or the program snapshot failing — is a hard `ToolchainError`:
//! non-zero exit, and the remedy comply knows. A sidecar timeout fails the run
//! the same way. Only a project without any tsconfig stays graceful.
//! It prints a one-line stderr notice and no diagnostics.
//!
//! The sidecar checks only the files `probe` keeps. The others still group
//! their configs, so routing and the toolchain check see the whole request.

mod probe;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use rustc_hash::{FxHashMap, FxHashSet};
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

/// Run the enabled custom type-aware rules over `files`. A partial scan
/// passes the project's other TS-family files as `reference`: a changed type
/// is compared against their types, but only `files` get diagnostics. A full
/// scan passes none.
#[must_use = "diagnostics from the type-aware sidecar must be reported"]
pub fn lint_files(
    files: &[&SourceFile],
    reference: &[&SourceFile],
    config: &Config,
) -> Result<Vec<Diagnostic>> {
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

    let rule_ids: Vec<&str> = enabled.iter().map(|m| m.id).collect();
    // Serial on purpose: this runs on the sidecar's OS thread, which rayon
    // workers join. Waiting here on rayon jobs deadlocks once a worker that
    // took one of them steals the engine task blocked on this thread.
    let mut probe = probe::Probe::for_rules(&rule_ids);
    let syntax: Vec<probe::ProbeSyntax> = files.iter().map(|f| probe.syntax(&f.path)).collect();
    let duplicate_references = if rule_ids.contains(&DUPLICATE_TYPE_RULE)
        && syntax.iter().any(|s| s.declares_type())
    {
        type_declaring_references(reference, &mut probe)
    } else {
        Vec::new()
    };
    let files: Vec<(&SourceFile, bool)> = files
        .iter()
        .zip(syntax)
        .map(|(f, s)| (*f, probe.keeps(s)))
        .collect();
    // Thresholds the sidecar needs, resolved from the authoritative TOML so the
    // single source of truth stays Rust-side. These rules are TS-family, so the
    // language-keyed lookup uses TypeScript.
    let min_dup_properties = config.threshold(
        DUPLICATE_TYPE_RULE,
        "min_properties",
        crate::files::Language::TypeScript,
    );
    let Some(mut request) =
        build_request(&files, &duplicate_references, &rule_ids, min_dup_properties)
    else {
        eprintln!("comply: no tsconfig.json found — skipping type-aware rules.");
        return Ok(vec![]);
    };

    let path_env = std::env::var_os("PATH");
    if let Some(dir) = tsrs_api_dir(&request.project_dir, path_env.as_deref()) {
        request.body["tsrs"] = serde_json::json!(lossy(&dir));
    }
    let response = run_sidecar(&request.project_dir, &request.body.to_string())?;

    if let Some(err) = response.error.as_deref() {
        return Err(sidecar_error(err).into());
    }

    Ok(map_diagnostics(
        response.diagnostics,
        &enabled,
        &request.canon_to_orig,
    ))
}

const DUPLICATE_TYPE_RULE: &str = "no-duplicate-type-definition";

/// A duplicate-type reference and its object shapes (`None`: any shape).
type TypeReference<'a> = (&'a SourceFile, Option<Vec<probe::TypeShape>>);

/// The `reference` files declaring an interface or a type alias: only such a
/// node is a duplicate-type candidate.
fn type_declaring_references<'a>(
    reference: &[&'a SourceFile],
    probe: &mut probe::Probe,
) -> Vec<TypeReference<'a>> {
    reference
        .iter()
        .filter_map(|f| match probe.reference(&f.path) {
            probe::Reference::Skip => None,
            probe::Reference::Keep { shapes } => Some((*f, shapes)),
        })
        .collect()
}

/// A sidecar request and what reading its response needs.
struct SidecarRequest {
    body: serde_json::Value,
    /// The first group config's directory: the sidecar's cwd.
    project_dir: PathBuf,
    /// Canonical path → the path comply discovered.
    canon_to_orig: FxHashMap<String, PathBuf>,
}

/// The sidecar request over `files ∪ reference`, deduplicated on the
/// canonical path. Each file of `files` comes with whether the probe kept it:
/// a dropped file groups its config and is sent as `unchecked`. A non-empty
/// `reference` adds `report`: the canonical kept `files`, the only ones the
/// sidecar reports on. It adds `shapes` too: each reference's known shapes.
/// `None` when no file has a tsconfig above it.
fn build_request(
    files: &[(&SourceFile, bool)],
    reference: &[TypeReference<'_>],
    rule_ids: &[&str],
    min_dup_properties: usize,
) -> Option<SidecarRequest> {
    // The sidecar identifies files by their canonical path; keep a map back to
    // the path comply discovered so reported diagnostics match the rest of the
    // run (config filtering, diff-only normalization all key on that path).
    // `files` go last so their spelling wins over a reference spelling.
    let mut canon_to_orig: FxHashMap<String, PathBuf> = FxHashMap::default();
    let mut abs_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut report: Vec<String> = Vec::with_capacity(files.len());
    let mut checked: FxHashSet<String> = FxHashSet::default();
    let mut shapes: BTreeMap<String, &[probe::TypeShape]> = BTreeMap::new();
    for (f, is_report, is_checked, file_shapes) in reference
        .iter()
        .map(|(f, file_shapes)| (*f, false, true, file_shapes.as_deref()))
        .chain(files.iter().map(|(f, is_kept)| (*f, true, *is_kept, None)))
    {
        let Ok(canon) = std::fs::canonicalize(&f.path) else {
            continue;
        };
        if let Some(file_shapes) = file_shapes {
            shapes.insert(lossy(&canon), file_shapes);
        }
        if is_checked {
            checked.insert(lossy(&canon));
            if is_report {
                report.push(lossy(&canon));
            }
        }
        canon_to_orig.insert(lossy(&canon), f.path.clone());
        abs_files.insert(canon);
    }
    let abs_files: Vec<PathBuf> = abs_files.into_iter().collect();
    let (mut groups, references) = group_by_tsconfig(&abs_files);
    for group in &mut groups {
        let (kept, unchecked) = std::mem::take(&mut group.files)
            .into_iter()
            .partition(|file| checked.contains(file));
        group.files = kept;
        group.unchecked = unchecked;
    }
    let first_config = groups.iter().find_map(|group| group.config.as_deref())?;
    let project_dir = Path::new(first_config)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut body = serde_json::json!({
        "groups": groups,
        "references": references,
        "rules": rule_ids,
        "config": { DUPLICATE_TYPE_RULE: { "min_properties": min_dup_properties } },
    });
    if !reference.is_empty() {
        report.sort();
        report.dedup();
        body["report"] = serde_json::json!(report);
        body["shapes"] = serde_json::json!(shapes);
    }
    Some(SidecarRequest {
        body,
        project_dir,
        canon_to_orig,
    })
}

/// First tsrs tested against the sidecar's checker calls.
const TSRS_API_FLOOR: &str = "7.1.0";

/// The tsrs package dir behind oxlint's `tsrs-lint`.
/// `None` when that tsrs predates the checker API.
/// The sidecar prefers tsrs over typescript-go.
/// It answers the same queries in half the CPU.
fn tsrs_api_dir(project_dir: &Path, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let bin = crate::toolchain::find_node_bin(project_dir, "tsrs-lint", path_env)?;
    let package = crate::toolchain::installed_package(&bin, "tsrs")?;
    crate::toolchain::require_at_least(
        "tsrs",
        &package.version,
        &package.dir,
        TSRS_API_FLOOR,
        "npm install -g tsrs",
    )
    .is_ok()
    .then_some(package.dir)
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

/// Files sharing their nearest `tsconfig.json`: the config the sidecar tries
/// first for them. `config` is `None` for files with no tsconfig above them.
/// Paths are spelled as the sidecar compares them, canonical and lossy UTF-8.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
struct TsconfigGroup {
    config: Option<String>,
    files: Vec<String>,
    /// Files the probe dropped. The sidecar routes them only to open the
    /// programs its import fallback searches.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unchecked: Vec<String>,
}

/// Group the canonical `files` by nearest `tsconfig.json`, sorted by config
/// path with the config-less group last, and map every config reachable from
/// a group's config to its existing project references, both canonical.
fn group_by_tsconfig(files: &[PathBuf]) -> (Vec<TsconfigGroup>, BTreeMap<String, Vec<String>>) {
    let mut nearest: FxHashMap<PathBuf, Option<PathBuf>> = FxHashMap::default();
    let mut by_config: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
    let mut loose = Vec::new();
    for file in files {
        match file.parent().and_then(|dir| nearest_tsconfig(dir, &mut nearest)) {
            Some(config) => by_config.entry(config).or_default().push(lossy(file)),
            None => loose.push(lossy(file)),
        }
    }
    let references = reference_graph(by_config.keys());
    let mut groups: Vec<TsconfigGroup> = by_config
        .into_iter()
        .map(|(config, files)| TsconfigGroup {
            config: Some(lossy(&config)),
            files,
            unchecked: Vec::new(),
        })
        .collect();
    if !loose.is_empty() {
        groups.push(TsconfigGroup {
            config: None,
            files: loose,
            unchecked: Vec::new(),
        });
    }
    for group in &mut groups {
        group.files.sort();
    }
    (groups, references)
}

/// The `tsconfig.json` in `dir` or its nearest ancestor, memoized per
/// directory.
fn nearest_tsconfig(
    dir: &Path,
    memo: &mut FxHashMap<PathBuf, Option<PathBuf>>,
) -> Option<PathBuf> {
    if let Some(found) = memo.get(dir) {
        return found.clone();
    }
    let candidate = dir.join("tsconfig.json");
    let found = if candidate.is_file() {
        Some(candidate)
    } else {
        dir.parent().and_then(|parent| nearest_tsconfig(parent, memo))
    };
    memo.insert(dir.to_path_buf(), found.clone());
    found
}

/// The existing project references of every config reachable from `roots`,
/// sorted, with reference chains bounded by `TSCONFIG_MAX_DEPTH`. A config
/// without references has no entry.
fn reference_graph<'a>(roots: impl Iterator<Item = &'a PathBuf>) -> BTreeMap<String, Vec<String>> {
    let mut graph = BTreeMap::new();
    let mut seen: FxHashSet<PathBuf> = FxHashSet::default();
    let mut queue: VecDeque<(PathBuf, u8)> = roots.map(|root| (root.clone(), 0)).collect();
    while let Some((config, depth)) = queue.pop_front() {
        if depth >= crate::project::TSCONFIG_MAX_DEPTH || !seen.insert(config.clone()) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&config) else {
            continue;
        };
        let mut refs: Vec<PathBuf> = crate::project::tsconfig_reference_paths(&raw)
            .iter()
            .filter_map(|reference| {
                std::fs::canonicalize(crate::project::resolve_reference(&config, reference)).ok()
            })
            .filter(|reference| reference.is_file())
            .collect();
        if refs.is_empty() {
            continue;
        }
        refs.sort();
        refs.dedup();
        graph.insert(lossy(&config), refs.iter().map(|reference| lossy(reference)).collect());
        queue.extend(refs.into_iter().map(|reference| (reference, depth + 1)));
    }
    graph
}

fn lossy(path: &Path) -> String {
    path.to_string_lossy().into_owned()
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
            what: "type-aware analysis needs a TypeScript 7 checker API, but neither \
                   tsrs >= 7.1 nor any of typescript >= 7, @typescript/native or \
                   @typescript/native-preview could be resolved from the project"
                .to_owned(),
            install_cmd: "npm install -g tsrs, or npm install --save-dev typescript@^7"
                .to_owned(),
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

    // ── tsconfig grouping ───────────────────────────────────────────────────

    /// Writes `files` (path, content) under a fresh canonical temp dir.
    fn fixture(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (rel, content) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        (dir, root)
    }

    fn group(root: &Path, config: Option<&str>, files: &[&str]) -> TsconfigGroup {
        TsconfigGroup {
            config: config.map(|c| lossy(&root.join(c))),
            files: files.iter().map(|f| lossy(&root.join(f))).collect(),
            unchecked: Vec::new(),
        }
    }

    #[test]
    fn groups_files_by_nearest_tsconfig_with_loose_files_last() {
        let (_dir, root) = fixture(&[
            ("packages/b/tsconfig.json", "{}"),
            ("packages/b/src/y.ts", ""),
            ("packages/b/src/x.ts", ""),
            ("packages/a/tsconfig.json", "{}"),
            ("packages/a/src/deep/a.ts", ""),
            ("loose.ts", ""),
        ]);
        let mut files: Vec<PathBuf> = [
            "loose.ts",
            "packages/b/src/y.ts",
            "packages/a/src/deep/a.ts",
            "packages/b/src/x.ts",
        ]
        .iter()
        .map(|f| root.join(f))
        .collect();
        let expected = vec![
            group(&root, Some("packages/a/tsconfig.json"), &["packages/a/src/deep/a.ts"]),
            group(
                &root,
                Some("packages/b/tsconfig.json"),
                &["packages/b/src/x.ts", "packages/b/src/y.ts"],
            ),
            group(&root, None, &["loose.ts"]),
        ];
        assert_eq!(group_by_tsconfig(&files).0, expected);
        files.reverse();
        assert_eq!(group_by_tsconfig(&files).0, expected, "order-independent");
    }

    #[test]
    fn maps_the_references_reachable_from_a_solution_root() {
        let (_dir, root) = fixture(&[
            (
                "tsconfig.json",
                "{\n  // solution root\n  \"files\": [],\n  \"compilerOptions\": {\"paths\": {\"@/*\": [\"./src/*\"]}},\n  \
                 \"references\": [{\"path\": \"./tsconfig.node.json\"}, {\"path\": \"./packages/a\"}, /* gone */ {\"path\": \"./missing\"}],\n}\n",
            ),
            ("tsconfig.node.json", r#"{"files":["vite.config.ts"]}"#),
            // A cycle back to the root ends where it started.
            ("packages/a/tsconfig.json", r#"{"references":[{"path":"../.."}]}"#),
            ("src/main.ts", ""),
        ]);
        let (_, references) = group_by_tsconfig(&[root.join("src/main.ts")]);
        let config = |rel: &str| lossy(&root.join(rel));
        let expected = BTreeMap::from([
            (
                config("tsconfig.json"),
                vec![config("packages/a/tsconfig.json"), config("tsconfig.node.json")],
            ),
            (config("packages/a/tsconfig.json"), vec![config("tsconfig.json")]),
        ]);
        assert_eq!(references, expected);
    }

    // ── partial-scan reference set ──────────────────────────────────────────

    fn ts_file(path: PathBuf) -> SourceFile {
        SourceFile {
            path,
            language: crate::files::Language::TypeScript,
        }
    }

    #[test]
    fn only_type_declaring_files_are_duplicate_references() {
        let (_dir, root) = fixture(&[
            ("expressions.ts", "const typeName = 1;\nexport const x = typeName + 1;\n"),
            ("interface.ts", "export interface A { a: number }\n"),
            ("alias.ts", "type B = { b: number };\n"),
            ("global.ts", "export {};\ndeclare global { interface W { w: number } }\n"),
            ("broken.ts", "export type = ;\n"),
        ]);
        for (name, declares) in [
            ("expressions.ts", false),
            ("interface.ts", true),
            ("alias.ts", true),
            ("global.ts", true),
            ("broken.ts", true),
        ] {
            let mut probe = probe::Probe::for_rules(&[]);
            let reference = probe.reference(&root.join(name));
            assert_eq!(reference != probe::Reference::Skip, declares, "{name}");
        }
    }

    #[test]
    fn an_unreadable_reference_counts_as_declaring_a_type() {
        let (_dir, root) = fixture(&[("plain.ts", "export const x = 1;\n")]);
        let plain = ts_file(root.join("plain.ts"));
        let unprobed = ts_file(root.join("missing.ts"));
        let mut probe = probe::Probe::for_rules(&[]);
        let kept = type_declaring_references(&[&plain, &unprobed], &mut probe);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].0.path, unprobed.path);
        assert!(kept[0].1.is_none(), "an unprobed reference may hold any shape");
    }

    #[test]
    fn request_reports_only_the_changed_files_of_the_union() {
        let (_dir, root) = fixture(&[
            ("tsconfig.json", "{}"),
            ("src/a.ts", ""),
            ("src/b.ts", "export interface B { y: 1; x: 1 }\n"),
            ("src/c.ts", "export type = ;\n"),
        ]);
        let changed = ts_file(root.join("src/./a.ts"));
        let reference = [
            ts_file(root.join("src/a.ts")),
            ts_file(root.join("src/./b.ts")),
            ts_file(root.join("src/c.ts")),
        ];
        let reference: Vec<&SourceFile> = reference.iter().collect();
        let reference = type_declaring_references(&reference, &mut probe::Probe::for_rules(&[]));
        let a = lossy(&root.join("src/a.ts"));
        let b = lossy(&root.join("src/b.ts"));
        let c = lossy(&root.join("src/c.ts"));

        let request = build_request(&[(&changed, true)], &reference, &["r"], 4).unwrap();
        assert_eq!(request.body["groups"][0]["files"], serde_json::json!([a, b, c]));
        assert_eq!(request.body["report"], serde_json::json!([a]));
        // Keyed by the spelling of `groups`, or the sidecar misses them.
        // An unparsable reference has no entry: any shape.
        assert_eq!(
            request.body["shapes"],
            serde_json::json!({ b.clone(): [{ "names": ["x", "y"], "is_open": true }] })
        );

        let reference = [ts_file(root.join("src/a.ts")), ts_file(root.join("src/b.ts"))];
        let reference: Vec<TypeReference<'_>> = reference.iter().map(|f| (f, None)).collect();
        let request = build_request(&[(&changed, true)], &reference, &["r"], 4).unwrap();
        assert_eq!(request.body["groups"][0]["files"], serde_json::json!([a, b]));
        assert_eq!(request.body["report"], serde_json::json!([a]));
        assert_eq!(request.body["shapes"], serde_json::json!({}));
        // The changed file's spelling wins over its reference spelling.
        assert_eq!(request.canon_to_orig[&a], changed.path);
        assert_eq!(request.project_dir, root);

        let request = build_request(&[(&changed, true)], &[], &["r"], 4).unwrap();
        assert_eq!(request.body["groups"][0]["files"], serde_json::json!([a]));
        assert!(request.body.get("report").is_none());
    }

    // A dropped file still groups its config, so the sidecar resolves the
    // toolchain and routes from the same configs; it is never reported.
    #[test]
    fn request_sends_a_dropped_file_as_unchecked() {
        let (_dir, root) = fixture(&[
            ("pkg/tsconfig.json", "{}"),
            ("pkg/a.ts", ""),
            ("pkg/b.ts", ""),
            ("tsconfig.json", "{}"),
            ("c.ts", ""),
        ]);
        let [a, b, c] = ["pkg/a.ts", "pkg/b.ts", "c.ts"].map(|f| ts_file(root.join(f)));

        let request = build_request(&[(&a, true), (&c, false)], &[(&b, None)], &["r"], 4).unwrap();

        let path = |rel: &str| lossy(&root.join(rel));
        assert_eq!(
            request.body["groups"],
            serde_json::json!([
                { "config": path("pkg/tsconfig.json"), "files": [path("pkg/a.ts"), path("pkg/b.ts")] },
                { "config": path("tsconfig.json"), "files": [], "unchecked": [path("c.ts")] },
            ])
        );
        assert_eq!(request.body["report"], serde_json::json!([path("pkg/a.ts")]));
        assert_eq!(request.project_dir, root.join("pkg"));
    }

    #[cfg(unix)]
    #[test]
    fn tsrs_api_dir_is_the_tsrs_behind_tsrs_lint_from_7_1_on() {
        use crate::toolchain::test_support::{canonical_tmp, install_package};
        let (_tmp, tmp) = canonical_tmp();
        let empty_path = std::ffi::OsString::new();
        let project = tmp.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        assert_eq!(tsrs_api_dir(&project, Some(&empty_path)), None, "no tsrs");

        for (version, expected) in [
            ("0.20.0", None),
            ("7.1.0-rc.4", None),
            ("7.1.0", Some(project.join("node_modules/tsrs"))),
        ] {
            let _ = std::fs::remove_dir_all(project.join("node_modules"));
            install_package(&project, "tsrs", version, "tsrs-lint");
            assert_eq!(tsrs_api_dir(&project, Some(&empty_path)), expected, "{version}");
        }
    }

    // ── fail-loud sidecar errors (#5941, #8109) ─────────────────────────────

    // A `package-not-found` cause is a hard error carrying the exact install
    // command, so `main` renders an instruction rather than a crash banner.
    #[test]
    fn sidecar_error_package_not_found_is_installable() {
        let err = sidecar_error("package-not-found");
        assert!(
            matches!(&err, ToolchainError::Missing { install_cmd, .. }
                if install_cmd == "npm install -g tsrs, or npm install --save-dev typescript@^7"),
            "{err:?}"
        );
        assert!(
            err.to_string()
                .starts_with("type-aware analysis needs a TypeScript 7 checker API"),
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
