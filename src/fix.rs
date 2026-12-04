//! `--fix` runs the oxlint and clippy fixers, then comply's own.
//! Loose `.rs` files outside a Cargo workspace are skipped.

use anyhow::{Context, Result};
use rustc_hash::{FxHashMap, FxHashSet};
use std::ops::Range;
use std::path::Path;
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;

use crate::config::Config;
use crate::diagnostic::Diagnostic;
use crate::files::{Divergence, Language, SourceFile};
use crate::output::{path_line, warn};
use crate::rules::{
    copy_apostrophe_style, french_nbsp_before_punctuation, no_raw_invisible_character,
};
use crate::toolchain::ToolchainError;

/// How long one fixer may run.
/// A cold build of a large workspace is slow.
const FIX_TIMEOUT: Duration = Duration::from_secs(3600);

/// Run every available auto-fixer on the discovered files. Returns
/// the number of fixer invocations that exited successfully — useful
/// for the caller's "comply: ran N fixers" status line.
pub fn apply_fixes(
    discovered: &[SourceFile],
    config: &Config,
    divergence: Option<&Divergence>,
) -> Result<usize> {
    let mut runs: usize = 0;
    let ts_files: Vec<&SourceFile> = discovered
        .iter()
        .filter(|f| f.language.is_typescript_family())
        .collect();
    let rs_files: Vec<&SourceFile> = discovered
        .iter()
        .filter(|f| f.language == Language::Rust)
        .collect();
    let is_clippy_fixing = !rs_files.is_empty();
    // Refused before any fixer writes.
    if is_clippy_fixing {
        refuse_divergent_crates(&rs_files, divergence)?;
        crate::clippy::refuse_hiding_cargo_configs()?;
        crate::clippy::refuse_hiding_manifests(&rs_files)?;
    }

    // A failed or partial oxlint fix fails `--fix`.
    // The lint fails the same way.
    if !ts_files.is_empty() && crate::oxlint::is_available() {
        run_oxlint_fix(&ts_files, config)?;
        runs = runs.saturating_add(1);
    }

    if is_clippy_fixing {
        runs = runs.saturating_add(run_clippy_fix(&rs_files, config)?);
    }

    Ok(runs)
}

/// Rewrites copy typography findings on disk, then drops them.
/// Returns how many it rewrote. Paths resolve against `root`.
/// A file that fails stays untouched and reported.
pub fn rewrite_copy(diagnostics: &mut Vec<Diagnostic>, root: &Path) -> usize {
    let mut by_path: FxHashMap<Arc<Path>, Vec<usize>> = FxHashMap::default();
    for (index, diagnostic) in diagnostics.iter().enumerate() {
        let is_copy = [
            french_nbsp_before_punctuation::META.id,
            no_raw_invisible_character::META.id,
            copy_apostrophe_style::META.id,
        ]
        .contains(&diagnostic.rule_id.as_ref());
        if is_copy && remedy(&diagnostic.message).is_some() {
            by_path
                .entry(Arc::clone(&diagnostic.path))
                .or_default()
                .push(index);
        }
    }
    let mut rewritten = FxHashSet::default();
    for (path, indices) in by_path {
        let file = root.join(&path);
        let findings: Vec<&Diagnostic> = indices.iter().map(|&i| &diagnostics[i]).collect();
        match rewrite_file(&file, &findings) {
            Ok(()) => rewritten.extend(indices),
            Err(e) => warn(&format!("left {} untouched: {e:#}", path_line(&file))),
        }
    }
    let kept = std::mem::take(diagnostics)
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !rewritten.contains(index))
        .map(|(_, diagnostic)| diagnostic);
    diagnostics.extend(kept);
    rewritten.len()
}

/// Applies every finding's edit to `file`, or none.
fn rewrite_file(file: &Path, findings: &[&Diagnostic]) -> Result<()> {
    let mut text = std::fs::read_to_string(file).context("cannot read it")?;
    let mut edits = findings
        .iter()
        .map(|finding| edit(&text, finding))
        .collect::<Option<Vec<_>>>()
        .context("a finding no longer matches its text")?;
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    for (range, replacement) in edits {
        text.replace_range(range, replacement);
    }
    anyhow::ensure!(parses(file, &text), "the fixed text does not parse");
    std::fs::write(file, text).context("cannot write it")
}

/// The byte range a finding rewrites, and its text.
fn edit<'a>(text: &str, finding: &'a Diagnostic) -> Option<(Range<usize>, &'a str)> {
    let (start, len) = finding.span?;
    let replacement = remedy(&finding.message)?;
    let range = if finding.rule_id == french_nbsp_before_punctuation::META.id {
        // The escape goes before the mark, replacing a plain space.
        let has_space = text.get(..start)?.ends_with(' ');
        let space_start = start.checked_sub(usize::from(has_space))?;
        space_start..start
    } else {
        start..start.checked_add(len)?
    };
    text.get(range.clone())?;
    Some((range, replacement))
}

/// The remedy a message names after `write \``.
fn remedy(message: &str) -> Option<&str> {
    let (_, rest) = message.split_once("write `")?;
    rest.split_once('`').map(|(replacement, _)| replacement)
}

/// True when `text` parses as the language of `path`.
fn parses(path: &Path, text: &str) -> bool {
    match Language::from_path(path) {
        Some(Language::Rust) => {
            let mut parser = tree_sitter::Parser::new();
            crate::parsing::parse_with_grammar(&mut parser, Language::Rust, text.as_bytes())
                .is_some_and(|tree| !tree.root_node().has_error())
        }
        // oxc, since tree-sitter's TS grammar rejects JSX in a `.js`.
        Some(language) if language.is_typescript_family() => {
            let allocator = oxc_allocator::Allocator::default();
            let source_type = crate::oxc_helpers::source_type_for_path(path);
            let parsed = oxc_parser::Parser::new(&allocator, text, source_type).parse();
            parsed.errors.is_empty() && !parsed.panicked
        }
        _ => true,
    }
}

/// Spawn `oxlint --fix --config <generated> -- <files>` on the TS/JS
/// batch. We pass the same generated oxlintrc the lint mode uses, so
/// `--fix` only edits rules comply considers active. Without the
/// config flag, oxlint would run with defaults and miss most fixes.
fn run_oxlint_fix(files: &[&SourceFile], config: &Config) -> Result<()> {
    let bindings = crate::rules::collect_oxlint_bindings();
    let rule_entries: Vec<crate::oxlint_config::RuleEntry> = bindings
        .iter()
        .map(|(key, _, sev)| (*key, *sev, crate::oxlint::options_for(key, config)))
        .collect();
    let config_file = crate::oxlint_config::generate(&rule_entries)
        .context("failed to generate oxlintrc for --fix run")?;

    let mut cmd = crate::oxlint::pinned::tools(files)?.oxlint();
    cmd.args(["--fix", "--format", "json", crate::oxlint::NO_IGNORE]);
    cmd.arg("-c").arg(config_file.path());
    cmd.arg("--");
    for f in files {
        cmd.arg(&f.path);
    }
    let output = crate::runner_helpers::run_bounded(&mut cmd, FIX_TIMEOUT, "oxlint")?
        .ok_or_else(|| ran_past("oxlint --fix"))?;
    if !output.status.success() && output.status.code() != Some(1) {
        // oxlint exits 1 when there are still violations after fixing,
        // which is the normal case — don't treat it as an error.
        return Err(failed("oxlint --fix", &output).into());
    }
    crate::oxlint::ensure_fix_reached_all(&output.stdout, &output.stderr, files.len())?;
    // `config_file` keeps the temp file alive until here so oxlint
    // could read it; dropping it now removes the file from disk.
    drop(config_file);
    Ok(())
}

/// Refuses the differing Rust files of `files`' workspaces.
/// `cargo clippy --fix` rewrites whole crates, unstaged edits too.
fn refuse_divergent_crates(files: &[&SourceFile], divergence: Option<&Divergence>) -> Result<()> {
    let is_rust = |path: &Path| path.extension().is_some_and(|ext| ext == "rs");
    let how = "would have cargo clippy --fix rewrite them";
    let roots = crate::clippy::group_by_workspace(files)
        .into_keys()
        .flatten();
    for root in roots {
        crate::files::refuse_divergent_under(divergence, &root, is_rust, how)?;
    }
    Ok(())
}

/// Run `cargo clippy --fix --allow-dirty --allow-staged` once per
/// distinct workspace touched by the input files, on the packages that
/// own them. Returns the number of workspaces fixed.
/// A failed fix fails `--fix`, as oxlint's does.
fn run_clippy_fix(files: &[&SourceFile], config: &Config) -> Result<usize> {
    let mut runs: usize = 0;
    let workspaces = crate::clippy::group_by_workspace(files);
    let mut skipped: Vec<&Path> = Vec::new();

    for (workspace, files_in_ws) in workspaces {
        match workspace {
            Some(root) => {
                let packages = crate::runner_helpers::cargo_package_args(&root, &files_in_ws);
                invoke_clippy_fix(&root, &packages, config, &files_in_ws)?;
                runs = runs.saturating_add(1);
            }
            None => {
                for f in files_in_ws {
                    skipped.push(&f.path);
                }
            }
        }
    }

    if !skipped.is_empty() {
        eprintln!(
            "comply: clippy --fix skipped {} loose file(s) — no Cargo.toml \
             in any ancestor:{}",
            skipped.len(),
            crate::toolchain::named_paths(&skipped, crate::toolchain::NAMED_FILES)
        );
    }

    Ok(runs)
}

/// Spawn `cargo clippy --fix` for one workspace on `packages`
/// (`-p` flags from `cargo_package_args`). Clippy fixes whole crates,
/// so other files of those packages may be edited too.
fn invoke_clippy_fix(
    workspace: &Path,
    packages: &[String],
    config: &Config,
    files: &[&SourceFile],
) -> Result<()> {
    let manifest = workspace.join("Cargo.toml");
    let clippy_conf = crate::clippy::config_writer::materialize(config, workspace, files)?;
    let bindings = crate::rules::collect_clippy_bindings();
    let lint_args = crate::clippy::lint_args(&bindings, config);
    let (key, val) = crate::clippy::config_writer::env_var_for_dir(&clippy_conf.dir);
    // Test features reach test targets only, as in the lint.
    for run in crate::clippy::test_features(workspace)?.runs(packages) {
        let mut cmd = crate::clippy::build_command("cargo-clippy", &["clippy"], workspace)?;
        cmd.args(run);
        cmd.args([
            "--fix",
            // clippy refuses dirty or staged trees without these.
            "--allow-dirty",
            "--allow-staged",
            "--quiet",
            "--manifest-path",
        ]);
        cmd.arg(&manifest);
        cmd.env(&key, &val);
        crate::clippy::use_sqlx_query_cache(&mut cmd, workspace);
        cmd.arg("--").args(&lint_args);

        let output = crate::runner_helpers::run_bounded(&mut cmd, FIX_TIMEOUT, "cargo")?
            .ok_or_else(|| ran_past("cargo clippy --fix"))?;
        if !output.status.success() && output.status.code() != Some(101) {
            return Err(failed("cargo clippy --fix", &output).into());
        }
    }
    Ok(())
}

/// A fixer stopped at `FIX_TIMEOUT`.
fn ran_past(fixer: &str) -> ToolchainError {
    ToolchainError::Unusable {
        what: format!(
            "{fixer} ran past {} s and was stopped",
            FIX_TIMEOUT.as_secs()
        ),
    }
}

/// A fixer that failed, with an excerpt of its stderr.
fn failed(fixer: &str, output: &Output) -> ToolchainError {
    ToolchainError::Unusable {
        what: format!(
            "{fixer} exited with {}: {}",
            output.status,
            crate::runner_helpers::excerpt(&output.stderr)
        ),
    }
}
