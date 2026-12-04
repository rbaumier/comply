//! Runs cargo clippy and maps its JSON to comply diagnostics.
//! A file joins a crate through `mod` or `include!`.
//! Files no pass compiles as code are named, not passed.

mod all_args;
mod all_lints;
pub(crate) mod cache;
pub(crate) mod config_writer;
mod provenance;
mod remap;
mod rustup;
mod schema;
mod target_dir;

use anyhow::{Context, Result};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::Config;
use crate::diagnostic::{Diagnostic, Severity};
use crate::files::SourceFile;
use crate::output::path_line;
use crate::project::import_index::{ImportIndex, is_conventional_rust_crate_root};
use crate::rules::meta::RuleMeta;
use crate::toolchain::{Unanalyzed, report_gaps, report_unanalyzed};
use schema::{CargoMessage, RustcDiagnostic, RustcSpan};

/// The manifest file of a cargo package.
const MANIFEST: &str = "Cargo.toml";

/// How long one cargo pass may run.
/// A cold build of a large workspace is slow.
const CLIPPY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3600);

/// Clippy findings on `files`, remapped to comply rules.
/// A git scope lints only the packages owning `files`.
/// `index` places a file without a Cargo.toml in its crate.
/// No source cargo compiles may diverge.
#[must_use = "diagnostics from clippy must be reported"]
pub fn lint_files(
    files: &[&SourceFile],
    config: &Config,
    index: &ImportIndex,
    unanalyzed: Unanalyzed<'_>,
    divergence: Option<&crate::files::Divergence>,
) -> Result<Vec<Diagnostic>> {
    if files.is_empty() {
        return Ok(vec![]);
    }
    let bindings = crate::rules::collect_clippy_bindings();
    let remap = remap::build_table(&bindings);
    let lint_args = lint_args(&bindings, config);

    let mut groups = group_by_workspace(files);
    // A file outside packages joins the crate declaring it.
    let mut loose = Vec::new();
    for file in groups.remove(&None).unwrap_or_default() {
        match declaring_workspace(index, &file.path) {
            Some(root) => groups.entry(Some(root)).or_default().push(file),
            None => loose.push(file),
        }
    }
    let mut runs = Vec::new();
    // Every root's clippy.toml is built before any clippy run starts.
    for (root, files_in_ws) in groups.into_iter().filter_map(|(ws, f)| Some((ws?, f))) {
        let clippy_conf = config_writer::materialize(config, &root, &files_in_ws)?;
        runs.push((root, files_in_ws, clippy_conf));
    }

    let mut diagnostics = Vec::new();
    let mut compiled = FxHashSet::default();
    let mut roots = FxHashSet::default();
    let mut judged = loose;
    for (root, files_in_ws, clippy_conf) in runs {
        let file_filter: FxHashSet<PathBuf> = files_in_ws
            .iter()
            .map(|f| canonicalize_or_self(&f.path))
            .collect();
        let Layout {
            members,
            root: cargo_root,
            build_dir,
            test_features,
        } = workspace_layout(&root)?;
        let (files_in_ws, outside) = split_by_membership(&root, &files_in_ws, &members);
        if !outside.is_empty() {
            let files: Vec<&SourceFile> = outside.values().flatten().copied().collect();
            report_unanalyzed(&outside_message(&root, &outside), &files, unanalyzed)?;
        }
        let packages = match unanalyzed {
            Unanalyzed::Refuse => crate::runner_helpers::cargo_package_args(&root, &files_in_ws),
            Unanalyzed::Note(_) => vec!["--workspace".to_owned()],
        };
        let cargo_runs = test_features.runs(&packages);
        let mut provenance = provenance::Provenance::open(&cargo_root, &build_dir)?;
        let manifest = root.join(MANIFEST);
        let mut run = |pass| {
            let invoke = || invoke_clippy(&root, &cargo_runs, &lint_args, &clippy_conf.dir, pass);
            let output = provenance.pass(&manifest, invoke)?;
            clippy_conf.ensure_unchanged()?;
            Ok::<_, anyhow::Error>(output)
        };
        let mut output = run(Pass::Lint)?;
        ensure_config_accepted(&clippy_conf, &output.stdout)?;
        ensure_compiled(&root, &output)?;
        compiled.extend(compiled_sources(&root, &members, &output.stdout)?);
        roots.extend(target_roots(&output.stdout));
        if denied_lints(&output.stdout).next().is_some() {
            ensure_compiled(&root, &run(Pass::Check)?)?;
            let capped = run(Pass::Capped)?;
            ensure_compiled(&root, &capped)?;
            ensure_packages_linted(&root, &files_in_ws, &output.stdout, &capped.stdout)?;
            compiled.extend(compiled_sources(&root, &members, &capped.stdout)?);
            roots.extend(target_roots(&capped.stdout));
            output = capped;
        }
        provenance.save()?;
        judged.extend(files_in_ws);
        diagnostics.extend(parse_clippy_jsonl(
            &output.stdout,
            &root,
            &file_filter,
            &remap,
        )?);
    }

    // What cargo compiled must match the judged revision.
    // Nor may the build change what comply judged.
    crate::files::recheck(divergence, compiled.iter().map(PathBuf::as_path))?;
    // Any pass's dep-info vouches for a file, even across workspaces.
    // It also lists what `include_str!` reads: only a module counts.
    let (read, uncompiled): (Vec<&SourceFile>, Vec<&SourceFile>) = judged
        .into_iter()
        .partition(|file| compiled.contains(&canonicalize_or_self(&file.path)));
    let mut packages = FxHashMap::default();
    let as_text: Vec<&SourceFile> = read
        .into_iter()
        .filter(|file| {
            let path = canonicalize_or_self(&file.path);
            !is_module(index, &path, &roots, &mut packages)
        })
        .collect();
    let gaps: Vec<(PathBuf, String)> = [
        (uncompiled_why(uncompiled.len()), uncompiled),
        (as_text_why(as_text.len()), as_text),
    ]
    .into_iter()
    .flat_map(|(why, files)| {
        files
            .into_iter()
            .map(move |file| (file.path.clone(), why.clone()))
    })
    .collect();
    report_gaps(gaps, unanalyzed)?;

    Ok(diagnostics)
}

/// The workspace of a crate whose `mod` items reach `file`.
/// `#[path]` lets a crate read a file outside every package.
fn declaring_workspace(index: &ImportIndex, file: &Path) -> Option<PathBuf> {
    let mut seen = FxHashSet::default();
    let mut pending = vec![file.to_path_buf()];
    while let Some(module) = pending.pop() {
        for declarer in index.rust_mod_declarers(&module) {
            if let Some(root) = crate::runner_helpers::find_cargo_workspace_root(declarer) {
                return Some(root);
            }
            if seen.insert(declarer.to_path_buf()) {
                pending.push(declarer.to_path_buf());
            }
        }
    }
    None
}

/// The root file of each target a pass compiled.
/// A fresh target counts too.
fn target_roots(stdout: &[u8]) -> impl Iterator<Item = PathBuf> + '_ {
    envelopes(stdout)
        .filter(|envelope| envelope.reason == "compiler-artifact")
        .filter_map(|envelope| envelope.target?.src_path)
        .map(|root| canonicalize_or_self(Path::new(&root)))
}

/// True when a root, `mod` or macro makes `path` code.
/// Else it is judged on its package's files.
/// `packages` caches each package's index.
fn is_module(
    index: &ImportIndex,
    path: &Path,
    roots: &FxHashSet<PathBuf>,
    packages: &mut FxHashMap<PathBuf, ImportIndex>,
) -> bool {
    if roots.contains(path) || is_conventional_rust_crate_root(path) {
        return true;
    }
    // A macro, or an `include!` path it builds, may declare it.
    let name = crate::rules::rust_orphan_module::module_name(path);
    let dir = crate::rules::rust_orphan_module::declaring_dir(path);
    let declares = |index: &ImportIndex| {
        index.is_declared_rust_module(path)
            || index.has_unresolved_rust_mod(name)
            || index.has_opaque_rust_mods_in(dir)
    };
    if declares(index) {
        return true;
    }
    let package = path
        .parent()
        .and_then(|dir| crate::project::walk_up_finding(dir, MANIFEST));
    package.is_some_and(|package| {
        declares(
            packages
                .entry(package)
                .or_insert_with_key(|package| package_index(package)),
        )
    })
}

/// Directories no crate declares a module in.
const UNDECLARED_DIRS: [&str; 3] = ["target", "node_modules", ".git"];

/// Every Rust file under `dir`, indexed, pruned directories included.
fn package_index(dir: &Path) -> ImportIndex {
    let files: Vec<SourceFile> = ignore::WalkBuilder::new(dir)
        .standard_filters(false)
        .filter_entry(|entry| {
            let name = entry.file_name().to_str().unwrap_or_default();
            !UNDECLARED_DIRS.contains(&name)
        })
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "rs"))
        .map(|entry| SourceFile {
            path: entry.into_path(),
            language: crate::files::Language::Rust,
        })
        .collect();
    let refs: Vec<&SourceFile> = files.iter().collect();
    ImportIndex::build(&refs)
}

/// Why clippy compiled none of `count` Rust files.
fn uncompiled_why(count: usize) -> String {
    let (host, other) = if cfg!(target_os = "macos") {
        ("macos", "linux")
    } else {
        (std::env::consts::OS, "macos")
    };
    format!(
        "cargo clippy compiled none of these {count} Rust file(s): \
         no `mod` item or `include!` of a built target reaches them. \
         A cfg off on this {host} host leaves a file out, as \
         `#[cfg(target_os = \"{other}\")] pub mod {other};` does. \
         List a file no build of this host compiles in .complyignore"
    )
}

/// Why rustc read `count` Rust files as text only.
fn as_text_why(count: usize) -> String {
    format!(
        "rustc read these {count} Rust file(s), but no `mod` item or literal `include!` \
         makes them code. `include_str!` and `include_bytes!` read a file as text; \
         comply does not follow an `include!` whose path a macro builds. \
         List a file read as text in .complyignore"
    )
}

/// The `-W`/`-A` flags after `--`, shared by lint and `--fix`.
/// Clippy fingerprints them, so a difference re-lints the workspace.
pub(crate) fn lint_args(
    bindings: &[(&'static str, &'static RuleMeta, Severity)],
    config: &Config,
) -> Vec<String> {
    let mut args = build_lint_args(bindings);
    let enabled = user_lints(config, |rule| rule.enabled == Some(true));
    args.extend(enabled.map(|lint| format!("-W{lint}")));
    let disabled = user_lints(config, |rule| rule.disabled == Some(true));
    args.extend(disabled.map(|lint| format!("-A{lint}")));
    args
}

/// The clippy lints of `comply.toml` that `is_picked` selects.
/// A typo is dropped, never handed to clippy.
fn user_lints(
    config: &Config,
    is_picked: fn(&crate::config::RuleConfig) -> bool,
) -> impl Iterator<Item = &str> {
    config
        .iter_rules()
        .filter(move |(_, rule)| is_picked(rule))
        .map(|(lint, _)| lint)
        .filter(|lint| is_known_clippy_lint(lint))
}

/// True if `rule_id` names a lint of `all_lints.rs`.
/// That list comes from `cargo clippy -- -W help`.
fn is_known_clippy_lint(rule_id: &str) -> bool {
    all_lints::ALL_CLIPPY_LINTS
        .iter()
        .any(|(name, _)| *name == rule_id)
}

/// `-W` for each bound lint, never `-D`.
/// The comply driver owns the exit code, not clippy.
fn build_lint_args(bindings: &[(&'static str, &'static RuleMeta, Severity)]) -> Vec<String> {
    bindings
        .iter()
        .map(|(lint, _, _)| format!("-W{lint}"))
        .collect()
}

/// Files by workspace root.
/// Those outside every workspace land under `None`.
pub(crate) fn group_by_workspace<'a>(
    files: &[&'a SourceFile],
) -> FxHashMap<Option<PathBuf>, Vec<&'a SourceFile>> {
    let mut out: FxHashMap<Option<PathBuf>, Vec<&'a SourceFile>> = FxHashMap::default();
    for f in files {
        let root = crate::runner_helpers::find_cargo_workspace_root(&f.path);
        out.entry(root).or_default().push(*f);
    }
    out
}

/// Builds `sqlx::query!` macros from the `.sqlx/` cache, as CI does.
/// They would reach the database at build time otherwise.
/// A `SQLX_OFFLINE` set by the caller wins.
pub(crate) fn use_sqlx_query_cache(cmd: &mut Command, workspace: &Path) {
    if workspace.join(".sqlx").is_dir() && std::env::var_os("SQLX_OFFLINE").is_none() {
        cmd.env("SQLX_OFFLINE", "true");
    }
}

/// The variables that change what cargo builds with.
/// Rustc flags may hide findings.
/// Wrappers, compilers and toolchains may skip clippy.
/// `cargo_command` sets the others.
const BUILD_ENV_VARS: [&str; 7] = [
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_BUILD_RUSTFLAGS",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    "RUSTUP_TOOLCHAIN",
    "CARGO_BUILD_RUSTC",
];

/// Drops what the caller's environment sets for cargo's builds.
/// Per-target rustflags and aliases go too.
fn drop_inherited_build_env(cmd: &mut Command) {
    let inherited = std::env::vars_os()
        .filter_map(|(key, _)| key.into_string().ok())
        .filter(|key| {
            let is_per_target = key.starts_with("CARGO_TARGET_") && key.ends_with("_RUSTFLAGS");
            is_per_target || key.starts_with("CARGO_ALIAS_")
        });
    for key in BUILD_ENV_VARS
        .map(str::to_owned)
        .into_iter()
        .chain(inherited)
    {
        cmd.env_remove(key);
    }
}

/// The tools comply runs from the toolchain's own directory.
/// Others, like cargo-shear, come from `cargo install`'s directory.
const TOOLCHAIN_TOOLS: [&str; 2] = ["cargo", "cargo-clippy"];

/// `program args` for `workspace`, deaf to the caller's cargo setup.
/// `program` is the tool itself, never an alias cargo resolves.
/// It runs the pinned toolchain, with no rustc wrapper.
pub(crate) fn cargo_command(
    program: &str,
    args: &[&str],
    workspace: &Path,
) -> Result<Command, crate::toolchain::ToolchainError> {
    let toolchain = rustup::pinned_toolchain(workspace)?;
    let mut cmd = if TOOLCHAIN_TOOLS.contains(&program) {
        Command::new(toolchain.tool(program)?)
    } else {
        let install = format!("cargo install {program}");
        Command::new(rustup::installed_tool(program, &install)?)
    };
    cmd.args(args);
    drop_inherited_build_env(&mut cmd);
    // A build script's git must not rewrite the judged index.
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    // An empty wrapper beats every cargo config, global ones too.
    // cargo-clippy then sets clippy-driver as its own.
    cmd.env("RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "");
    // `RUSTC` beats `build.rustc`.
    // cargo-clippy and cargo-shear run `CARGO`, never `PATH`'s cargo.
    cmd.env("RUSTC", toolchain.binary("rustc"))
        .env("CARGO", toolchain.binary("cargo"))
        .env("RUSTUP_TOOLCHAIN", &toolchain.channel);
    // cargo looks its subcommands up on `PATH`.
    // The toolchain's own come first.
    cmd.env("PATH", toolchain.path_first()?);
    Ok(cmd)
}

/// [`cargo_command`] for a command that builds `workspace`.
/// Beside mbx, it builds in comply's own directory.
pub(crate) fn build_command(
    program: &str,
    args: &[&str],
    workspace: &Path,
) -> Result<Command, crate::toolchain::ToolchainError> {
    let mut cmd = cargo_command(program, args, workspace)?;
    target_dir::apply(&mut cmd, workspace)?;
    Ok(cmd)
}

/// Whether `program args` succeeds, run as for the current directory.
/// A refused toolchain is not present.
/// The error says why.
pub(crate) fn probe_cargo_tool(
    program: &str,
    args: &[&str],
) -> Result<bool, crate::toolchain::ToolchainError> {
    let cwd =
        std::env::current_dir().map_err(|err| crate::toolchain::ToolchainError::Unusable {
            what: format!("comply cannot read its working directory: {err}"),
        })?;
    let mut cmd = cargo_command(program, args, &cwd)?;
    let probe = crate::runner_helpers::PROBE_TIMEOUT;
    let output = crate::runner_helpers::run_bounded(&mut cmd, probe, program);
    Ok(output
        .ok()
        .flatten()
        .is_some_and(|out| out.status.success()))
}

/// Most cargo config files comply reads, includes counted.
const MAX_CARGO_CONFIGS: usize = 256;

/// Refuses cargo configs whose settings hide findings.
/// Cargo reads one in each directory above its cwd.
/// Then it reads the global one, in `CARGO_HOME`.
/// Each config brings the files it includes.
/// Unparsable ones are refused too.
pub(crate) fn refuse_hiding_cargo_configs() -> Result<()> {
    let cwd = std::env::current_dir().context("failed to read the current directory")?;
    let home = rustup::cargo_home().map(|home| std::fs::canonicalize(&home).unwrap_or(home));
    let mut seen = FxHashSet::default();
    // Under HOME, `~/.cargo` is an ancestor too.
    let dirs = cwd
        .ancestors()
        .map(|dir| dir.join(".cargo"))
        .chain(home.clone())
        .filter(|dir| seen.insert(dir.clone()));
    let (mut project, mut global) = (Vec::new(), Vec::new());
    let mut read = FxHashSet::default();
    for dir in dirs {
        let found = if home.as_ref() == Some(&dir) {
            &mut global
        } else {
            &mut project
        };
        let mut pending =
            std::collections::VecDeque::from([dir.join("config"), dir.join("config.toml")]);
        while let Some(path) = pending.pop_front() {
            // Cargo keys a file by its path, links unresolved.
            // An include cycle still reads each path once.
            let is_new = read.insert(crate::rules::path_utils::normalize_lexical(&path));
            if read.len() > MAX_CARGO_CONFIGS {
                let what = format!(
                    "cargo configs include more than {MAX_CARGO_CONFIGS} files, more than \
                     comply checks. Include fewer files"
                );
                return Err(crate::toolchain::ToolchainError::Unusable { what }.into());
            }
            let config = if is_new { cargo_config(&path)? } else { None };
            let Some(config) = config else {
                continue;
            };
            let flags = hiding_settings(&config);
            if !flags.is_empty() {
                found.push(format!("{} ({})", path_line(&path), flags.join(" ")));
            }
            pending.extend(included(&path, &config));
        }
    }
    let mut remedies = Vec::new();
    if !project.is_empty() {
        remedies.push(format!(
            "{}: set lint levels in the [lints] table of Cargo.toml instead of these settings",
            project.join(", ")
        ));
    }
    if !global.is_empty() {
        remedies.push(format!(
            "{}: this global config reaches every project, so drop these settings from it",
            global.join(", ")
        ));
    }
    if remedies.is_empty() {
        return Ok(());
    }
    Err(crate::toolchain::ToolchainError::Unusable {
        what: format!(
            "these cargo configs allow or cap lints in rustflags, read rustflags from a file, \
             inject crate attributes, remap source paths, stop rustc before its lints, or set clippy's variables or \
             RUSTC_BOOTSTRAP in [env] or in a build script override's rustc-env, so clippy \
             would hide findings. {}",
            remedies.join(". ")
        ),
    }
    .into())
}

/// Most bytes comply reads of one cargo config.
const CARGO_CONFIG_BYTES: u64 = 1024 * 1024;

/// The cargo config at `path`, if there is one.
/// A config comply cannot read or parse is refused.
/// The refusal never quotes it. An included file may hold secrets.
fn cargo_config(path: &Path) -> Result<Option<toml::Table>> {
    let refused = |why: String| crate::toolchain::ToolchainError::Unusable {
        what: format!(
            "comply cannot judge {}, so it cannot tell whether it hides findings: {why}",
            path_line(path)
        ),
    };
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(refused(err.to_string()).into()),
    };
    // A FIFO or a device would block the read.
    if !meta.is_file() {
        return Err(refused("it is not a regular file".to_owned()).into());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| {
            file.take(CARGO_CONFIG_BYTES.saturating_add(1))
                .read_to_end(&mut bytes)
        })
        .map_err(|err| refused(err.to_string()))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > CARGO_CONFIG_BYTES {
        let why = format!(
            "it holds more than {} MiB",
            CARGO_CONFIG_BYTES / (1024 * 1024)
        );
        return Err(refused(why).into());
    }
    let text = String::from_utf8(bytes).map_err(|_| refused("it is not UTF-8".to_owned()))?;
    // Cargo may parse what comply cannot.
    let config = text
        .parse::<toml::Table>()
        .map_err(|err| refused(format!("it does not parse at {}", position(&text, &err))))?;
    Ok(Some(config))
}

/// Where `err` sits in `text`: line and column.
fn position(text: &str, err: &toml::de::Error) -> String {
    let Some(span) = err.span() else {
        return "an unknown position".to_owned();
    };
    let before = text.get(..span.start).unwrap_or_default();
    let line = before.matches('\n').count().saturating_add(1);
    let last = before.rsplit('\n').next().unwrap_or_default();
    let column = last.chars().count().saturating_add(1);
    format!("line {line}, column {column}")
}

/// The files the cargo config at `path` includes.
/// Cargo reads them relative to that config's directory.
fn included(path: &Path, config: &toml::Table) -> Vec<PathBuf> {
    let dir = path.parent().unwrap_or(path);
    let names = crate::config_files::cargo_includes(config).into_iter();
    names.map(|name| dir.join(name)).collect()
}

/// The settings in a cargo config that hide findings.
/// Rustflags carry them, in any table.
/// So does an `[env]` variable, which clippy-driver reads.
/// A build script override's `rustc-env` reaches clippy-driver too.
fn hiding_settings(config: &toml::Table) -> Vec<String> {
    let env_vars = config
        .get("env")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(toml::Table::keys)
        .filter(|name| is_hiding_variable(name))
        .map(|name| format!("[env] {name}"));
    let overrides = values_named(config, "rustc-env")
        .into_iter()
        .filter_map(toml::Value::as_table)
        .flat_map(toml::Table::keys)
        .filter(|name| is_hiding_variable(name))
        .map(|name| format!("rustc-env {name}"));
    // A profile's `trim-paths` remaps source paths.
    let trims = values_named(config, "trim-paths")
        .into_iter()
        .filter(|value| is_trimming(value))
        .map(|_| "trim-paths".to_owned());
    // Each target triple may repeat one setting.
    let mut shown = FxHashSet::default();
    values_named(config, "rustflags")
        .into_iter()
        .flat_map(rustflags_words)
        .filter(|flag| is_hiding_flag(flag))
        .chain(env_vars)
        .chain(overrides)
        .chain(trims)
        .filter(|flag| shown.insert(flag.clone()))
        .collect()
}

/// Whether `trim-paths` value `value` remaps any path.
/// `false`, `"none"` and an empty list remap none.
fn is_trimming(value: &toml::Value) -> bool {
    match value {
        toml::Value::Boolean(is_set) => *is_set,
        toml::Value::String(scope) => scope != "none",
        toml::Value::Array(scopes) => !scopes.is_empty(),
        // Cargo rejects other values; comply stays wary.
        _ => true,
    }
}

/// Refuses manifests whose profiles hide findings.
/// Cargo reads rustflags and `trim-paths` in a profile.
/// The workspace and package manifests of `files` count.
/// comply reads them before cargo starts.
pub(crate) fn refuse_hiding_manifests(files: &[&SourceFile]) -> Result<()> {
    let manifests: BTreeSet<PathBuf> = files
        .iter()
        .filter_map(|file| {
            let root = crate::runner_helpers::find_cargo_workspace_root(&file.path)?;
            let owner = crate::runner_helpers::owning_manifest(&root, &file.path);
            Some([
                Some(root.join(MANIFEST)),
                owner.map(|(manifest, _)| manifest),
            ])
        })
        .flatten()
        .flatten()
        .collect();
    let mut found = Vec::new();
    for manifest in &manifests {
        let profiles = cargo_config(manifest)?.and_then(|table| table.get("profile").cloned());
        let profiles = profiles.as_ref().and_then(toml::Value::as_table);
        let flags = profiles.map_or_else(Vec::new, hiding_settings);
        if !flags.is_empty() {
            found.push(format!("{} ({})", path_line(manifest), flags.join(" ")));
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    Err(crate::toolchain::ToolchainError::Unusable {
        what: format!(
            "these Cargo.toml profiles allow or cap lints in rustflags, or remap source paths, \
             so clippy would hide findings. {}: set lint levels in the [lints] table instead",
            found.join(", ")
        ),
    }
    .into())
}

/// Whether setting `name` for clippy-driver may hide findings.
/// A clippy variable may.
/// So may `RUSTC_BOOTSTRAP`, which opens every `-Z` option.
fn is_hiding_variable(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.contains("CLIPPY") || upper == "RUSTC_BOOTSTRAP"
}

/// Every value named `key` in `config`, at any depth.
/// Cargo reads `rustflags` in `build`, `target`, `host` and `profile` tables.
/// It reads `rustc-env` in a `target` table's override.
fn values_named<'a>(config: &'a toml::Table, key: &str) -> Vec<&'a toml::Value> {
    let mut pending = std::collections::VecDeque::from([config]);
    let mut found = Vec::new();
    while let Some(table) = pending.pop_front() {
        found.extend(table.get(key));
        pending.extend(table.values().filter_map(toml::Value::as_table));
    }
    found
}

/// The words of a rustflags string or array.
fn rustflags_words(value: &toml::Value) -> Vec<String> {
    match value {
        toml::Value::String(flags) => flags.split_whitespace().map(str::to_owned).collect(),
        toml::Value::Array(flags) => flags
            .iter()
            .filter_map(toml::Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// `-Z` options that may hide findings.
/// A crate attribute may allow lints.
/// A remapped path names no judged file.
/// The others stop rustc before its lints.
const HIDING_UNSTABLE_OPTIONS: [&str; 6] = [
    "crate-attr",
    "no-analysis",
    "parse-crate-root-only",
    "remap-cwd-prefix",
    "remap-path-scope",
    "unpretty",
];

/// Long options that may hide findings.
/// They allow or cap lints, or remap source paths.
const HIDING_LONG_OPTIONS: [&str; 4] = [
    "--allow",
    "--cap-lints",
    "--remap-path-prefix",
    "--remap-path-scope",
];

/// Whether `word` allows or caps lints, as `-Awarnings` does.
/// So may an argument file, a remap, or `-Z`.
/// A warn, deny or forbid hides nothing.
fn is_hiding_flag(word: &str) -> bool {
    // rustc reads `_` in an option name as `-`.
    let option = word.trim_start_matches("-Z").replace('_', "-");
    let is_unstable = HIDING_UNSTABLE_OPTIONS
        .iter()
        .any(|name| option.starts_with(name));
    let is_long = HIDING_LONG_OPTIONS.iter().any(|long| {
        word.strip_prefix(long)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
    });
    word.starts_with("-A") || word.starts_with('@') || is_unstable || is_long
}

/// One cargo run over a workspace.
///
/// A lint the code denies fails its crate.
/// Cargo then builds nothing that depends on it.
/// The last two passes judge what it hid.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// Clippy, with the lint levels the code sets.
    Lint,
    /// rustc alone, with the levels the code sets.
    Check,
    /// Clippy, with every denied lint lowered to a warning.
    /// It lowers rustc's own lints too, so [`Pass::Check`] judges those.
    Capped,
}

/// Runs one cargo pass over `workspace`, capturing its output.
/// `runs` holds each run's packages, targets and features.
/// Outputs join; a failed run's status wins.
/// `clippy_conf_dir` holds the generated `clippy.toml`.
fn invoke_clippy(
    workspace: &Path,
    runs: &[Vec<String>],
    lint_args: &[String],
    clippy_conf_dir: &Path,
    pass: Pass,
) -> Result<std::process::Output> {
    let mut joined = std::process::Output {
        status: std::process::ExitStatus::default(),
        stdout: Vec::new(),
        stderr: Vec::new(),
    };
    for run in runs {
        let output = invoke_run(workspace, run, lint_args, clippy_conf_dir, pass)?;
        if joined.status.success() {
            joined.status = output.status;
        }
        joined.stdout.extend(output.stdout);
        joined.stderr.extend(output.stderr);
    }
    Ok(joined)
}

/// Runs cargo once for `pass`, with the arguments `run`.
fn invoke_run(
    workspace: &Path,
    run: &[String],
    lint_args: &[String],
    clippy_conf_dir: &Path,
    pass: Pass,
) -> Result<std::process::Output> {
    let manifest = workspace.join(MANIFEST);
    // Cargo's own `check` wins over any alias of that name.
    let mut cmd = if pass == Pass::Check {
        build_command("cargo", &["check"], workspace)?
    } else {
        build_command("cargo-clippy", &["clippy"], workspace)?
    };
    cmd.args(run);
    cmd.args([
        // One failed crate must not hide an unrelated one.
        "--keep-going",
        "--message-format=json",
        "--quiet",
        // `is_unused_dependency_denied` reads cargo's errors as plain text.
        "--color=never",
        // `build.warnings` would hide the warnings, or fail on them.
        "--config",
        "build.warnings=\"warn\"",
        "--manifest-path",
    ]);
    cmd.arg(&manifest);
    if pass != Pass::Check {
        cmd.arg("--").args(lint_args);
    }
    if pass == Pass::Capped {
        cmd.args(["--cap-lints", "warn"]);
    }
    let (key, val) = config_writer::env_var_for_dir(clippy_conf_dir);
    cmd.env(key, val);
    use_sqlx_query_cache(&mut cmd, workspace);

    let tool = format!("`cargo clippy` for {}", path_line(&manifest));
    let Some(output) = crate::runner_helpers::run_bounded(&mut cmd, CLIPPY_TIMEOUT, &tool)? else {
        return Err(crate::toolchain::ToolchainError::Unusable {
            what: format!(
                "cargo ran past {}s on {}; no Rust file there was linted",
                CLIPPY_TIMEOUT.as_secs(),
                path_line(&manifest)
            ),
        }
        .into());
    };
    refuse_unreadable_lines(&output.stdout, &manifest)?;

    // The exit code is not read here.
    // Clippy exits non-zero on findings and on build failures.
    // Only the JSON stream tells them apart.
    Ok(output)
}

/// Refuses a run whose generated `clippy.toml` clippy rejected.
/// Clippy then lints nothing.
/// Each error names the line its key came from.
fn ensure_config_accepted(conf: &config_writer::ClippyConf, stdout: &[u8]) -> Result<()> {
    let generated = canonicalize_or_self(&conf.dir.join("clippy.toml"));
    let mut rejections: Vec<String> = Vec::new();
    for diag in compiler_messages(stdout).filter(|diag| diag.level == "error") {
        let Some(span) = diag.spans.iter().find(|span| {
            span.is_primary && canonicalize_or_self(Path::new(&span.file_name)) == generated
        }) else {
            continue;
        };
        let line = span.text.first().map_or("", |line| line.text.trim());
        let hint: String = diag
            .children
            .iter()
            .flat_map(|child| &child.spans)
            .filter_map(|span| span.suggested_replacement.as_deref())
            .map(|key| format!(" (did you mean `{key}`?)"))
            .collect();
        let rejection = format!(
            "{}: {}: `{line}`{hint}",
            conf.origin_of(span.line_start, span.column_start),
            diag.message
        );
        // Clippy repeats the error for every crate of the workspace.
        if !rejections.contains(&rejection) {
            rejections.push(rejection);
        }
    }
    if rejections.is_empty() {
        return Ok(());
    }
    Err(crate::toolchain::ToolchainError::Unusable {
        what: format!(
            "clippy rejected its configuration and linted no Rust file:\n{}",
            rejections.join("\n")
        ),
    }
    .into())
}

/// How many build errors the refusal quotes.
const QUOTED_BUILD_ERRORS: usize = 5;

/// Refuses a run that could not build the workspace.
/// Rustc errors carry no `clippy::` code, so findings drop them.
/// A denied lint alone explains a failure without build errors.
fn ensure_compiled(workspace: &Path, output: &std::process::Output) -> Result<()> {
    let errors = build_errors(&output.stdout);
    let is_explained = output.status.success()
        || denied_lints(&output.stdout).next().is_some()
        || is_unused_dependency_denied(output.status.code(), &output.stderr);
    if errors.is_empty() && is_explained {
        return Ok(());
    }
    let detail = if errors.is_empty() {
        crate::runner_helpers::excerpt(&output.stderr)
    } else {
        errors
            .into_iter()
            .take(QUOTED_BUILD_ERRORS)
            .collect::<Vec<_>>()
            .join("\n")
    };
    Err(crate::toolchain::ToolchainError::Unusable {
        what: format!(
            "cargo clippy could not compile {}; no Rust file was linted.\n{detail}",
            path_line(workspace)
        ),
    }
    .into())
}

/// Cargo's exit code for a build that failed.
const CARGO_FAILED: i32 = 101;

/// Whether cargo's unused-dependency lint alone failed the run.
/// Cargo judges a package once it is built.
/// Any other failure prints an `error` line of its own.
fn is_unused_dependency_denied(code: Option<i32>, stderr: &[u8]) -> bool {
    const FINDING: &str = "error: unused dependency `";
    const TALLY: &str = "error: could not finalize `";
    let stderr = String::from_utf8_lossy(stderr);
    let errors: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("error"))
        .collect();
    code == Some(CARGO_FAILED)
        && errors.iter().any(|line| line.starts_with(FINDING))
        && errors
            .iter()
            .all(|line| line.starts_with(FINDING) || line.starts_with(TALLY))
}

/// How long `cargo metadata --no-deps` may run.
const METADATA_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// What `cargo metadata --no-deps` says of a workspace.
struct Layout {
    /// The members' manifests, as cargo resolves them.
    /// Globs, path dependencies and `exclude` all count.
    members: FxHashSet<PathBuf>,
    /// The workspace root, as cargo spells it.
    root: PathBuf,
    /// The directory holding cargo's units.
    build_dir: PathBuf,
    /// The features each member's tests need.
    test_features: TestFeatures,
}

/// Each member's `[package.metadata.comply] test-features`.
/// Its tests build with them, its shipped targets without.
pub(crate) struct TestFeatures {
    /// The features of each member that names some.
    by_package: BTreeMap<String, Vec<String>>,
    /// The members with a library target.
    libraries: BTreeSet<String>,
}

/// The target kinds `--lib` selects.
const LIBRARY_KINDS: [&str; 6] = ["lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"];

impl TestFeatures {
    /// Reads them from `cargo metadata`, refusing a malformed table.
    fn read(packages: &[schema::MetadataPackage]) -> Result<Self> {
        let mut read = Self {
            by_package: BTreeMap::new(),
            libraries: BTreeSet::new(),
        };
        for package in packages {
            let mut kinds = package.targets.iter().flat_map(|target| &target.kind);
            if kinds.any(|kind| LIBRARY_KINDS.contains(&kind.as_str())) {
                read.libraries.insert(package.name.clone());
            }
            let features = package_test_features(package)?;
            if !features.is_empty() {
                read.by_package.insert(package.name.clone(), features);
            }
        }
        Ok(read)
    }

    /// The arguments of each cargo run over `packages`.
    /// Without test features, one run takes every target.
    /// Cargo applies a feature to every target of a run.
    pub(crate) fn runs(&self, packages: &[String]) -> Vec<Vec<String>> {
        let is_selected = |name: &String| {
            packages
                .iter()
                .any(|arg| arg == "--workspace" || arg == name)
        };
        let features: Vec<String> = self
            .by_package
            .iter()
            .filter(|(name, _)| is_selected(name))
            .flat_map(|(name, features)| features.iter().map(move |f| format!("{name}/{f}")))
            .collect();
        let with = |targets: &[&str]| -> Vec<String> {
            let targets = targets.iter().map(|target| (*target).to_owned());
            packages.iter().cloned().chain(targets).collect()
        };
        if features.is_empty() {
            return vec![with(&["--all-targets"])];
        }
        // `--lib` fails when no selected package has a library.
        let shipped = if self.libraries.iter().any(is_selected) {
            with(&["--lib", "--bins", "--examples"])
        } else {
            with(&["--bins", "--examples"])
        };
        let mut tests = with(&["--tests", "--benches", "--features"]);
        tests.push(features.join(","));
        vec![shipped, tests]
    }
}

/// The `test-features` of `package`, each one a feature it declares.
fn package_test_features(package: &schema::MetadataPackage) -> Result<Vec<String>> {
    let Some(table) = package.metadata.get("comply") else {
        return Ok(Vec::new());
    };
    let refuse = |detail: String| crate::toolchain::ToolchainError::Unusable {
        what: format!(
            "{} ({}): [package.metadata.comply] {detail}; no Rust file was linted",
            package.name,
            path_line(&package.manifest_path)
        ),
    };
    let read: schema::ComplyMetadata =
        serde_json::from_value(table.clone()).map_err(|e| refuse(e.to_string()))?;
    let unknown = read
        .test_features
        .iter()
        .find(|feature| !package.features.contains_key(*feature));
    if let Some(feature) = unknown {
        let detail = format!("test-features names `{feature}`, not a feature of the package");
        return Err(refuse(detail).into());
    }
    Ok(read.test_features)
}

/// The test features of `workspace`'s members.
pub(crate) fn test_features(workspace: &Path) -> Result<TestFeatures> {
    workspace_layout(workspace).map(|layout| layout.test_features)
}

/// The members of `workspace`, and where cargo builds them.
fn workspace_layout(workspace: &Path) -> Result<Layout> {
    let manifest = workspace.join(MANIFEST);
    let mut cmd = build_command("cargo", &["metadata"], workspace)?;
    cmd.args(["--no-deps", "--format-version=1", "--manifest-path"])
        .arg(&manifest);
    let output = crate::runner_helpers::run_bounded(&mut cmd, METADATA_TIMEOUT, "cargo metadata")?;
    let unusable = |detail: String| crate::toolchain::ToolchainError::Unusable {
        what: format!(
            "cargo metadata could not read the workspace {}; no Rust file was linted.\n{detail}",
            path_line(workspace)
        ),
    };
    let Some(output) = output else {
        let limit = METADATA_TIMEOUT.as_secs();
        return Err(unusable(format!("It ran past {limit}s.")).into());
    };
    if !output.status.success() {
        return Err(unusable(crate::runner_helpers::excerpt(&output.stderr)).into());
    }
    let metadata: schema::Metadata =
        serde_json::from_slice(&output.stdout).context("failed to parse `cargo metadata`")?;
    let test_features = TestFeatures::read(&metadata.packages)?;
    let members = metadata
        .packages
        .into_iter()
        .map(|package| canonicalize_or_self(&package.manifest_path))
        .collect();
    Ok(Layout {
        members,
        root: metadata.workspace_root,
        build_dir: metadata
            .build_directory
            .unwrap_or(metadata.target_directory),
        test_features,
    })
}

/// A crate by its package name and manifest.
type Crate = (String, PathBuf);

/// The files of `members`' packages, then the others by crate.
/// A file outside every package stays with the first.
fn split_by_membership<'a>(
    workspace: &Path,
    files: &[&'a SourceFile],
    members: &FxHashSet<PathBuf>,
) -> (Vec<&'a SourceFile>, BTreeMap<Crate, Vec<&'a SourceFile>>) {
    let mut inside = Vec::with_capacity(files.len());
    let mut outside: BTreeMap<Crate, Vec<&SourceFile>> = BTreeMap::new();
    for &file in files {
        match crate::runner_helpers::owning_manifest(workspace, &file.path) {
            Some((manifest, package)) if !members.contains(&manifest) => {
                outside.entry((package, manifest)).or_default().push(file);
            }
            _ => inside.push(file),
        }
    }
    (inside, outside)
}

/// Names the crates cargo leaves out, by package and manifest.
/// Neither clippy nor cargo-shear sees them.
/// The refusal names their files, within its bound.
fn outside_message(workspace: &Path, outside: &BTreeMap<Crate, Vec<&SourceFile>>) -> String {
    let named = crate::toolchain::NAMED_FILES;
    let hidden = outside.len().saturating_sub(named);
    let more = (hidden > 0).then(|| format!("\nand {hidden} more crate(s)"));
    let crates: String = outside
        .keys()
        .take(named)
        .map(|(package, manifest)| {
            let manifest = manifest.strip_prefix(workspace).unwrap_or(manifest);
            format!("\n{package} ({})", path_line(manifest))
        })
        .chain(more)
        .collect();
    format!(
        "cargo clippy and cargo-shear did not analyze {} crate(s) outside the cargo \
         workspace {}:{crates}\nMake them members, or give them a [workspace] table",
        outside.len(),
        path_line(workspace),
    )
}

/// Refuse a package of `files` that no clippy pass linted.
/// A denied lint stops the first pass.
/// The capped pass lints past it.
fn ensure_packages_linted(
    workspace: &Path,
    files: &[&SourceFile],
    first: &[u8],
    capped: &[u8],
) -> Result<()> {
    let mut linted = linted_manifests(first);
    linted.extend(linted_manifests(capped));
    let hidden: BTreeSet<String> = files
        .iter()
        .filter_map(|file| crate::runner_helpers::owning_manifest(workspace, &file.path))
        .filter(|(manifest, _)| !linted.contains(manifest))
        .map(|(_, package)| package)
        .collect();
    if hidden.is_empty() {
        return Ok(());
    }
    let quoted: Vec<String> = denied_lints(first)
        .filter_map(|envelope| envelope.message)
        .take(QUOTED_BUILD_ERRORS)
        .map(|lint| lint.rendered.unwrap_or(lint.message))
        .collect();
    Err(crate::toolchain::ToolchainError::Unusable {
        what: format!(
            "cargo clippy did not lint {} in {}, even with lints capped after this denied lint:\n{}",
            hidden.into_iter().collect::<Vec<_>>().join(", "),
            path_line(workspace),
            quoted.join("\n")
        ),
    }
    .into())
}

/// The packages clippy linted in part, by manifest.
/// A denied lint proves it; so does an artifact.
/// A build script proves nothing of the code it serves.
fn linted_manifests(stdout: &[u8]) -> FxHashSet<PathBuf> {
    envelopes(stdout)
        .filter(|envelope| envelope.reason == "compiler-artifact")
        .chain(denied_lints(stdout))
        .filter(|envelope| {
            !envelope
                .target
                .as_ref()
                .is_some_and(|target| target.kind.iter().any(|kind| kind == "custom-build"))
        })
        .filter_map(|envelope| envelope.manifest_path)
        .map(|manifest| canonicalize_or_self(Path::new(&manifest)))
        .collect()
}

/// How many dep-info files comply reads for one clippy pass.
const DEP_INFO_FILES: usize = 10_000;
/// The largest dep-info file comply reads.
const DEP_INFO_BYTES: u64 = 16 * 1024 * 1024;

/// The sources rustc read for `members`, from the pass's dep-info.
/// Only the units of this pass count, fresh ones included.
fn compiled_sources(
    workspace: &Path,
    members: &FxHashSet<PathBuf>,
    stdout: &[u8],
) -> Result<FxHashSet<PathBuf>> {
    let units = envelopes(stdout)
        .filter(|envelope| envelope.reason == "compiler-artifact")
        .filter(|envelope| {
            envelope.manifest_path.as_ref().is_some_and(|manifest| {
                members.contains(&canonicalize_or_self(Path::new(manifest)))
            })
        })
        .flat_map(|envelope| envelope.filenames)
        .flat_map(|artifact| dep_info_files(Path::new(&artifact)));
    // Distinct files count: a unit's artifacts share one.
    let mut dep_info = BTreeSet::new();
    for file in units {
        dep_info.insert(file);
        if dep_info.len() > DEP_INFO_FILES {
            return Err(crate::toolchain::ToolchainError::Unusable {
                what: format!(
                    "the clippy pass in {} names more than {DEP_INFO_FILES} dep-info files, \
                     so comply could not tell which Rust files it compiled. \
                     Commit the packages in smaller sets, or exclude some from the cargo workspace",
                    path_line(workspace)
                ),
            }
            .into());
        }
    }
    let mut sources = FxHashSet::default();
    for file in dep_info {
        sources.extend(dep_info_sources(workspace, &file)?);
    }
    Ok(sources)
}

/// The dep-info files of the unit that wrote `artifact`.
/// Each is named after the artifact, without its `lib` prefix.
/// A stale unit's file may share the directory.
fn dep_info_files(artifact: &Path) -> Vec<PathBuf> {
    let Some(dir) = artifact.parent() else {
        return Vec::new();
    };
    let stem = artifact
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    [Some(stem.as_str()), stem.strip_prefix("lib")]
        .into_iter()
        .flatten()
        .map(|unit| dir.join(format!("{unit}.d")))
        .filter(|file| file.is_file())
        .collect()
}

/// The sources one dep-info file lists, resolved against `workspace`.
/// rustc writes each on a `path:` line of its own.
fn dep_info_sources(workspace: &Path, file: &Path) -> Result<Vec<PathBuf>> {
    let unreadable = || format!("failed to read the dep-info file {}", path_line(file));
    let reader = std::fs::File::open(file).with_context(unreadable)?;
    let size = reader.metadata().with_context(unreadable)?.len();
    if size > DEP_INFO_BYTES {
        return Err(crate::toolchain::ToolchainError::Unusable {
            what: format!(
                "the dep-info file {} holds {size} bytes, past the {} MiB comply reads. \
                 If it is stale, run `cargo clean -p` on its package; \
                 a crate that embeds a whole tree can leave the cargo workspace",
                path_line(file),
                DEP_INFO_BYTES / (1024 * 1024)
            ),
        }
        .into());
    }
    let mut sources = Vec::new();
    for line in BufReader::new(reader).lines() {
        let line = line.with_context(unreadable)?;
        if line.starts_with('#') || line.contains(": ") {
            continue;
        }
        if let Some(source) = line.strip_suffix(':') {
            let source = workspace.join(source.replace("\\ ", " "));
            sources.push(canonicalize_or_self(&source));
        }
    }
    Ok(sources)
}

/// rustc errors that stopped the build, as rustc rendered them.
/// A denied clippy lint counts as a finding.
/// rustc's own panic has level `error: internal compiler error`.
fn build_errors(stdout: &[u8]) -> Vec<String> {
    compiler_messages(stdout)
        .filter(|diag| diag.level.starts_with("error"))
        .filter(|diag| !is_clippy_lint(diag))
        .filter(|diag| !diag.message.starts_with("aborting due to"))
        .map(|diag| diag.rendered.unwrap_or(diag.message))
        .collect()
}

/// The clippy lints the code denies.
fn denied_lints(stdout: &[u8]) -> impl Iterator<Item = CargoMessage> + '_ {
    envelopes(stdout).filter(|envelope| {
        envelope
            .message
            .as_ref()
            .is_some_and(|diag| diag.level == "error" && is_clippy_lint(diag))
    })
}

fn is_clippy_lint(diag: &RustcDiagnostic) -> bool {
    diag.code
        .as_ref()
        .is_some_and(|code| code.code.starts_with("clippy::"))
}

fn compiler_messages(stdout: &[u8]) -> impl Iterator<Item = RustcDiagnostic> + '_ {
    envelopes(stdout)
        .filter(|envelope| envelope.reason == "compiler-message")
        .filter_map(|envelope| envelope.message)
}

/// cargo's messages, one per line of `stdout`.
/// Lines are split as bytes: raw bytes end no stream.
fn envelopes(stdout: &[u8]) -> impl Iterator<Item = CargoMessage> + '_ {
    stdout
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<CargoMessage>(line).ok())
}

/// Refuses cargo output holding a message comply cannot read.
/// Every cargo message carries a `reason` key.
/// Such a line may carry a finding.
/// Plain text is skipped.
fn refuse_unreadable_lines(stdout: &[u8], manifest: &Path) -> Result<()> {
    let key = b"\"reason\"";
    let unreadable = stdout
        .split(|byte| *byte == b'\n')
        .enumerate()
        .find(|(_, line)| {
            let is_message = line.windows(key.len()).any(|window| window == key);
            is_message && serde_json::from_slice::<CargoMessage>(line).is_err()
        });
    let Some((index, line)) = unreadable else {
        return Ok(());
    };
    Err(crate::toolchain::ToolchainError::Unusable {
        what: format!(
            "cargo wrote line {} of its output for {} in a form comply cannot read, \
             so a finding on it would be lost: {}",
            index.saturating_add(1),
            path_line(manifest),
            crate::runner_helpers::excerpt(line)
        ),
    }
    .into())
}

/// Comply diagnostics for the primary spans in `file_filter`.
/// A bound lint takes its comply id.
/// Another clippy lint keeps its own.
/// Rustc's own lints are left to the compiler.
fn parse_clippy_jsonl(
    stdout: &[u8],
    workspace_root: &Path,
    file_filter: &FxHashSet<PathBuf>,
    remap: &FxHashMap<String, &'static RuleMeta>,
) -> Result<Vec<Diagnostic>> {
    // `--all-targets` reports a finding once per target.
    let mut seen = FxHashSet::default();
    let mut found = Vec::new();
    for diag in compiler_messages(stdout) {
        let Some(finding) = clippy_finding(diag, workspace_root, file_filter, remap)? else {
            continue;
        };
        let is_new = seen.insert((
            finding.path.clone(),
            finding.line,
            finding.column,
            finding.rule_id.clone(),
            finding.message.clone(),
        ));
        if is_new {
            found.push(finding);
        }
    }
    Ok(found)
}

/// The finding of `diag`, if comply surfaces it.
/// A real file outside `file_filter` is not judged.
/// A finding on no real file is refused, never lost.
fn clippy_finding(
    diag: RustcDiagnostic,
    workspace_root: &Path,
    file_filter: &FxHashSet<PathBuf>,
    remap: &FxHashMap<String, &'static RuleMeta>,
) -> Result<Option<Diagnostic>> {
    let Some(code) = diag.code.as_ref().map(|code| code.code.clone()) else {
        return Ok(None);
    };
    let rule_id = match remap.get(&code) {
        Some(meta) => std::borrow::Cow::Borrowed(meta.id),
        None if code.starts_with("clippy::") => std::borrow::Cow::Owned(code.clone()),
        None => return Ok(None),
    };
    let Some(span) = diag.spans.iter().find(|s| s.is_primary) else {
        return Err(lost_finding(&code, None, &diag.message));
    };
    let span_path = span_path(span, workspace_root);
    if !file_filter.contains(&span_path) {
        return if span_path.is_file() {
            Ok(None)
        } else {
            Err(lost_finding(&code, Some(span), &diag.message))
        };
    }
    Ok(Some(Diagnostic {
        path: std::sync::Arc::from(span_path.as_path()),
        line: span.line_start.max(1),
        column: span.column_start.max(1),
        rule_id,
        message: with_disallowed_reason(diag.message, &diag.children, &code),
        severity: Severity::Error,
        span: None,
    }))
}

/// Refuses a finding comply cannot place in a real file.
/// Remapped source paths would lose it.
fn lost_finding(code: &str, span: Option<&RustcSpan>, message: &str) -> anyhow::Error {
    let place = span.map_or_else(
        || "no primary span".to_owned(),
        |span| {
            let file = path_line(Path::new(&span.file_name));
            format!("{file}, line {}", span.line_start)
        },
    );
    crate::toolchain::ToolchainError::Unusable {
        what: format!(
            "clippy reported {code} at {place}, which is no file of the workspace, \
             so comply cannot judge that finding: {}. Drop any rustflag that remaps source paths",
            crate::runner_helpers::excerpt(message.as_bytes())
        ),
    }
    .into()
}

/// The file of `span`, in the form `file_filter` holds.
/// Cargo names it in full or from the workspace root.
fn span_path(span: &RustcSpan, workspace_root: &Path) -> PathBuf {
    canonicalize_or_self(&workspace_root.join(&span.file_name))
}

/// Append the `reason` of a `disallowed-*` entry to clippy's message.
/// Provenance notes (`#[warn(clippy::…)]` on by default) name the lint.
fn with_disallowed_reason(message: String, children: &[RustcDiagnostic], code: &str) -> String {
    if !code.starts_with("clippy::disallowed_") {
        return message;
    }
    let reasons: Vec<&str> = children
        .iter()
        .filter(|c| c.level == "note" && !is_lint_level_note(&c.message))
        .map(|c| c.message.as_str())
        .collect();
    if reasons.is_empty() {
        return message;
    }
    format!("{message}: {}", reasons.join("; "))
}

/// Whether a note is rustc's lint-level provenance.
fn is_lint_level_note(message: &str) -> bool {
    [
        "`#[",
        "`-",
        "requested on the command line",
        "the lint level is defined",
    ]
    .iter()
    .any(|prefix| message.starts_with(prefix))
}

/// The canonical path, or `path` itself if that fails.
/// Cargo names files in full while the user may not.
pub(crate) fn canonicalize_or_self(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Create each of `files` under `dir`, empty.
    fn touch(dir: &Path, files: &[&str]) {
        for file in files {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
    }

    // An argument file or a crate attribute may hide findings.
    // rustc reads `crate_attr` as `crate-attr`.
    // So may rustflags in host and profile tables.
    #[test]
    fn hiding_settings_reach_argument_files_crate_attributes_and_every_table() {
        let config: toml::Table = "[build]\n\
             rustflags = [\"@lint.args\", \"-Z\", \"crate-attr=allow(clippy::all)\", \"-Zthreads=8\"]\n\
             [host]\n\
             rustflags = [\"-Zcrate-attr=allow(unused)\", \"-Zcrate_attr=allow(dead_code)\", \"-Z\", \"crate_attr=allow(unused)\"]\n\
             [host.x86_64-unknown-linux-gnu]\n\
             rustflags = [\"-Awarnings\"]\n\
             [profile.dev]\n\
             rustflags = [\"--cap-lints=allow\"]\n\
             [profile.dev.package.foo]\n\
             rustflags = [\"-Adead_code\"]\n"
            .parse()
            .unwrap();
        let flags = hiding_settings(&config);
        assert_eq!(
            flags,
            [
                "@lint.args",
                "crate-attr=allow(clippy::all)",
                "-Zcrate-attr=allow(unused)",
                "-Zcrate_attr=allow(dead_code)",
                "crate_attr=allow(unused)",
                "-Awarnings",
                "--cap-lints=allow",
                "-Adead_code"
            ],
            "{flags:?}"
        );
    }

    // Allows, caps and clippy variables hide findings.
    // So does `RUSTC_BOOTSTRAP`, which opens every `-Z` option.
    // Other levels, codegen and cfg flags never count.
    #[test]
    fn hiding_settings_are_allows_caps_and_clippy_variables() {
        let config: toml::Table = "[build]\n\
             rustflags = [\"-C\", \"target-cpu=native\", \"--cfg\", \"x\", \"-Dwarnings\", \"-Aunused\"]\n\
             [target.x86_64-unknown-linux-gnu]\n\
             rustflags = \"-W clippy::all --cap-lints=warn -L native=/opt --deny=unused \
             --allow=dead_code --force-warn=unused -F unsafe_code\"\n\
             [env]\n\
             CLIPPY_ARGS = { value = \"-Aclippy::all\", force = true }\n\
             __CLIPPY_INTERNAL_ARGS = \"\"\n\
             clippy_conf_dir = \"conf\"\n\
             RUSTC_BOOTSTRAP = \"1\"\n\
             RUST_LOG = \"debug\"\n"
            .parse()
            .unwrap();
        let flags = hiding_settings(&config);
        assert_eq!(
            flags,
            [
                "-Aunused",
                "--cap-lints=warn",
                "--allow=dead_code",
                "[env] CLIPPY_ARGS",
                "[env] RUSTC_BOOTSTRAP",
                "[env] __CLIPPY_INTERNAL_ARGS",
                "[env] clippy_conf_dir"
            ],
            "{flags:?}"
        );
    }

    // `trim-paths` remaps source paths, unless it trims none.
    #[test]
    fn hiding_settings_reach_trimmed_paths() {
        for (value, is_hiding) in [
            ("true", true),
            ("\"all\"", true),
            ("[\"macro\"]", true),
            ("false", false),
            ("\"none\"", false),
            ("[]", false),
        ] {
            let config: toml::Table = format!("[profile.dev]\ntrim-paths = {value}\n")
                .parse()
                .unwrap();
            let flags = hiding_settings(&config);
            assert_eq!(!flags.is_empty(), is_hiding, "{value}: {flags:?}");
        }
    }

    // Some `-Z` options stop rustc before its lints run.
    #[test]
    fn hiding_settings_reach_options_that_stop_rustc_early() {
        let config: toml::Table = "[build]\n\
             rustflags = [\"-Zno-analysis\", \"-Z\", \"parse_crate_root_only\", \"-Zunpretty=normal\", \"-Zthreads=8\"]\n"
            .parse()
            .unwrap();
        let flags = hiding_settings(&config);
        assert_eq!(
            flags,
            [
                "-Zno-analysis",
                "parse_crate_root_only",
                "-Zunpretty=normal"
            ],
            "{flags:?}"
        );
    }

    // A build script override sets variables on clippy-driver.
    // Clippy's variables and `RUSTC_BOOTSTRAP` may hide findings there.
    #[test]
    fn hiding_settings_reach_a_build_script_overrides_rustc_env() {
        let config: toml::Table = "[target.x86_64-unknown-linux-gnu.foo]\n\
             rustc-env = { CLIPPY_CONF_DIR = \"conf\", RUSTC_BOOTSTRAP = \"1\", RUST_LOG = \"x\" }\n\
             [target.'cfg(unix)'.bar.rustc-env]\n\
             clippy_args = \"\"\n"
            .parse()
            .unwrap();
        let flags = hiding_settings(&config);
        assert_eq!(
            flags,
            [
                "rustc-env clippy_args",
                "rustc-env CLIPPY_CONF_DIR",
                "rustc-env RUSTC_BOOTSTRAP"
            ],
            "{flags:?}"
        );
    }

    #[test]
    fn dep_info_files_name_only_the_unit_of_the_artifact() {
        // Flat layouts up to 1.99, then the per-unit one.
        let layouts = [
            ("deps/libcore_x-1.rmeta", "deps/core_x-1.d"),
            ("examples/libex-1.rmeta", "examples/ex-1.d"),
            ("examples/ex-1", "examples/ex-1.d"),
            ("debug/comply", "debug/comply.d"),
            (
                "build/comply/1/out/comply-1",
                "build/comply/1/out/comply-1.d",
            ),
        ];
        for (artifact, own) in layouts {
            let dir = tempfile::TempDir::new().unwrap();
            let artifact = dir.path().join(artifact);
            // A stale unit of a removed target shares the directory.
            let stale = artifact.with_file_name("stale-9.d");
            touch(dir.path(), &[own]);
            std::fs::write(&stale, "").unwrap();
            std::fs::write(&artifact, "").unwrap();
            let found = dep_info_files(&artifact);
            assert_eq!(found, vec![dir.path().join(own)], "{artifact:?}");
        }
    }

    /// One `compiler-artifact` line per artifact, from `manifest`.
    fn artifact_lines(manifest: &Path, artifacts: &[PathBuf]) -> Vec<u8> {
        artifacts
            .iter()
            .map(|artifact| {
                let line = serde_json::json!({
                    "reason": "compiler-artifact",
                    "manifest_path": manifest,
                    "filenames": [artifact],
                });
                format!("{line}\n")
            })
            .collect::<String>()
            .into_bytes()
    }

    #[test]
    fn compiled_sources_reads_only_the_own_dep_info_of_member_units() {
        let dir = tempfile::TempDir::new().unwrap();
        let ws = canonicalize_or_self(dir.path());
        let manifest = ws.join(MANIFEST);
        let examples = ws.join("target/debug/examples");
        std::fs::create_dir_all(&examples).unwrap();
        // Flat layout: a stale example's dep-info shares the directory.
        std::fs::write(examples.join("ex-1.d"), "examples/ex/main.rs:\n").unwrap();
        std::fs::write(examples.join("gone-9.d"), "examples/gone/helper.rs:\n").unwrap();
        let mut stdout = artifact_lines(&manifest, &[examples.join("ex-1")]);
        let other = ws.join("vendor/Cargo.toml");
        stdout.extend(artifact_lines(&other, &[examples.join("gone-9")]));
        let members = FxHashSet::from_iter([manifest]);
        let sources = compiled_sources(&ws, &members, &stdout).unwrap();
        let main = ws.join("examples/ex/main.rs");
        assert_eq!(sources, FxHashSet::from_iter([main]));
    }

    #[test]
    fn compiled_sources_counts_distinct_dep_info_files_up_to_its_bound() {
        let dir = tempfile::TempDir::new().unwrap();
        let ws = canonicalize_or_self(dir.path());
        let manifest = ws.join(MANIFEST);
        std::fs::create_dir_all(ws.join("deps")).unwrap();
        let over = DEP_INFO_FILES.saturating_add(1);
        let units: Vec<PathBuf> = (0..over).map(|n| ws.join(format!("deps/u-{n}"))).collect();
        for unit in &units {
            std::fs::write(unit.with_extension("d"), "").unwrap();
        }
        let members = FxHashSet::from_iter([manifest.clone()]);
        let run =
            |units: &[PathBuf]| compiled_sources(&ws, &members, &artifact_lines(&manifest, units));
        assert!(run(&units[..DEP_INFO_FILES.saturating_sub(1)]).is_ok());
        assert!(run(&units[..DEP_INFO_FILES]).is_ok());
        let error = run(&units).expect_err("one dep-info file past the bound");
        assert!(error.to_string().contains("smaller sets"), "{error}");
        // A unit named twice counts once, before the bound applies.
        let first = &units[..1];
        let twice: Vec<PathBuf> = first
            .iter()
            .chain(&units[..DEP_INFO_FILES])
            .cloned()
            .collect();
        assert!(run(&twice).is_ok());
        let twice_over: Vec<PathBuf> = first.iter().chain(&units).cloned().collect();
        assert!(run(&twice_over).is_err());
    }

    #[test]
    fn dep_info_sources_lists_the_path_lines_only() {
        let dir = tempfile::TempDir::new().unwrap();
        let ws = canonicalize_or_self(dir.path());
        let file = ws.join("ex-1.d");
        let dep_info = "/t/ex-1: src/main.rs src/a\\ b.rs\n\nsrc/main.rs:\nsrc/a\\ b.rs:\n\n\
                        # env-dep:X=1\n";
        std::fs::write(&file, dep_info).unwrap();
        let sources = dep_info_sources(&ws, &file).unwrap();
        assert_eq!(sources, [ws.join("src/main.rs"), ws.join("src/a b.rs")]);
    }

    // The layout rustc 1.100 writes for a spaced path.
    // It names `a: b.rs`, a colon then a space.
    #[test]
    fn dep_info_sources_reads_a_path_holding_a_colon_and_a_space() {
        let dir = tempfile::TempDir::new().unwrap();
        let ws = canonicalize_or_self(dir.path());
        let file = ws.join("m13.d");
        let dep_info = "/t/m13.d: /c/clippy.toml src/lib.rs src/a:\\ b.rs Cargo.toml\n\n\
                        /t/libm13.rmeta: /c/clippy.toml src/lib.rs src/a:\\ b.rs Cargo.toml\n\n\
                        /c/clippy.toml:\nsrc/lib.rs:\nsrc/a:\\ b.rs:\nCargo.toml:\n\n\
                        # env-dep:CLIPPY_CONF_DIR=/c\n";
        std::fs::write(&file, dep_info).unwrap();
        let sources = dep_info_sources(&ws, &file).unwrap();
        let expected = [
            PathBuf::from("/c/clippy.toml"),
            ws.join("src/lib.rs"),
            ws.join("src/a: b.rs"),
            ws.join("Cargo.toml"),
        ];
        assert_eq!(sources, expected);
    }

    #[test]
    fn dep_info_sources_reads_files_up_to_its_bound() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("big.d");
        let sized = |len: u64| {
            std::fs::File::create(&file).unwrap().set_len(len).unwrap();
            dep_info_sources(dir.path(), &file)
        };
        assert!(sized(DEP_INFO_BYTES.saturating_sub(1)).is_ok());
        assert!(sized(DEP_INFO_BYTES).is_ok());
        let error = sized(DEP_INFO_BYTES.saturating_add(1)).expect_err("one byte past it");
        assert!(error.to_string().contains("16 MiB"), "{error}");
    }

    #[test]
    fn only_a_denied_unused_dependency_explains_a_cargo_failure() {
        let lint = "error: unused dependency `idle`\n  --> Cargo.toml:9:1\n   |\n   \
                    = note: `cargo::unused_dependencies` is set to `deny` in `[lints]`\n\
                    error: could not finalize `app` (manifest) due to 1 previous error\n";
        assert!(is_unused_dependency_denied(Some(101), lint.as_bytes()));
        // A killed cargo judged nothing for sure.
        assert!(!is_unused_dependency_denied(None, lint.as_bytes()));
        for other in [
            "error: could not compile `b` (lib)\n",
            "error: failed to run custom build command for `b v0.1.0`\n",
            "error[E0583]: file not found for module `gone`\n",
        ] {
            let stderr = format!("{lint}{other}");
            assert!(
                !is_unused_dependency_denied(Some(101), stderr.as_bytes()),
                "{other}"
            );
        }
        assert!(!is_unused_dependency_denied(Some(101), b""));
        assert!(!is_unused_dependency_denied(
            Some(101),
            b"error: could not finalize `app` (manifest) due to 1 previous error\n"
        ));
    }

    #[test]
    fn build_errors_keeps_rustc_errors_and_leaves_denied_clippy_lints() {
        let json = br#"{"reason":"compiler-message","message":{"message":"mismatched types","code":{"code":"E0308"},"level":"error","rendered":"error[E0308]: mismatched types","spans":[]}}
{"reason":"compiler-message","message":{"message":"error communicating with database","code":null,"level":"error","spans":[]}}
{"reason":"compiler-message","message":{"message":"used unwrap","code":{"code":"clippy::unwrap_used"},"level":"error","spans":[]}}
{"reason":"compiler-message","message":{"message":"no errors encountered","code":null,"level":"error: internal compiler error","spans":[]}}
{"reason":"compiler-message","message":{"message":"aborting due to 2 previous errors","code":null,"level":"error","spans":[]}}
{"reason":"compiler-message","message":{"message":"unused variable","code":{"code":"unused_variables"},"level":"warning","spans":[]}}
{"reason":"build-finished","success":false}"#;
        assert_eq!(
            build_errors(json),
            vec![
                "error[E0308]: mismatched types".to_owned(),
                "error communicating with database".to_owned(),
                "no errors encountered".to_owned()
            ]
        );
    }

    /// `ensure_packages_linted` over `files` of members `a` and `b`.
    /// The first pass stops at a denied lint of `a`.
    fn judge_packages(files: &[&str], capped: &[&str]) -> Result<()> {
        let dir = tempfile::TempDir::new().unwrap();
        let root = canonicalize_or_self(dir.path());
        let manifest = |name: &str| root.join(name).join(MANIFEST);
        for name in ["a", "b"] {
            std::fs::create_dir_all(root.join(name).join("src")).unwrap();
            let package = format!("[package]\nname = \"{name}\"\n");
            std::fs::write(manifest(name), package).unwrap();
            std::fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
        }
        let first = format!(
            r#"{{"reason":"compiler-message","manifest_path":"{}","message":{{"message":"x","code":{{"code":"clippy::absurd_extreme_comparisons"}},"level":"error","rendered":"error: x < 0","spans":[]}}}}"#,
            manifest("a").display()
        );
        let capped: Vec<String> = capped
            .iter()
            .map(|name| {
                format!(
                    r#"{{"reason":"compiler-artifact","manifest_path":"{}","target":{{"kind":["lib"]}}}}"#,
                    manifest(name).display()
                )
            })
            .collect();
        let files: Vec<SourceFile> = files
            .iter()
            .map(|name| SourceFile {
                path: root.join(name).join("src/lib.rs"),
                language: crate::files::Language::Rust,
            })
            .collect();
        let files: Vec<&SourceFile> = files.iter().collect();
        ensure_packages_linted(
            &root,
            &files,
            first.as_bytes(),
            capped.join("\n").as_bytes(),
        )
    }

    #[test]
    fn a_package_the_capped_pass_lints_is_judged() {
        assert!(judge_packages(&["b"], &["a", "b"]).is_ok());
        // The denied lint proves `a` was linted.
        assert!(judge_packages(&["a"], &[]).is_ok());
    }

    #[test]
    fn a_package_no_pass_lints_is_refused() {
        let refusal = judge_packages(&["a", "b"], &["a"]).unwrap_err().to_string();
        assert!(refusal.contains("did not lint b in"), "{refusal}");
        assert!(refusal.contains("x < 0"), "{refusal}");
    }

    #[test]
    fn files_of_a_crate_outside_the_members_are_set_apart() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = canonicalize_or_self(dir.path());
        for (path, content) in [
            ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("a/src/lib.rs", ""),
            ("tools/x/Cargo.toml", "[package]\nname = \"x\"\n"),
            ("tools/x/src/lib.rs", ""),
            ("tools/x/src/main.rs", ""),
            ("scripts/loose.rs", ""),
        ] {
            let full = root.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, content).unwrap();
        }
        let files: Vec<SourceFile> = [
            "a/src/lib.rs",
            "tools/x/src/lib.rs",
            "scripts/loose.rs",
            "tools/x/src/main.rs",
        ]
        .iter()
        .map(|path| SourceFile {
            path: root.join(path),
            language: crate::files::Language::Rust,
        })
        .collect();
        let files: Vec<&SourceFile> = files.iter().collect();
        let members = FxHashSet::from_iter([root.join("a/Cargo.toml")]);

        let (inside, outside) = split_by_membership(&root, &files, &members);

        let inside: Vec<&Path> = inside.iter().map(|f| f.path.as_path()).collect();
        assert_eq!(
            inside,
            [root.join("a/src/lib.rs"), root.join("scripts/loose.rs")]
        );
        let x = [
            root.join("tools/x/src/lib.rs").display().to_string(),
            root.join("tools/x/src/main.rs").display().to_string(),
        ];
        let outside_paths: Vec<(&str, Vec<String>)> = outside
            .iter()
            .map(|((package, _), files)| {
                let paths = files.iter().map(|f| f.path.display().to_string());
                (package.as_str(), paths.collect())
            })
            .collect();
        assert_eq!(outside_paths, [("x", x.to_vec())]);
        let message = outside_message(&root, &outside);
        assert!(message.contains("1 crate(s) outside"), "{message}");
        assert!(message.ends_with("[workspace] table"), "{message}");
        assert!(message.contains("\nx (tools/x/Cargo.toml)\n"), "{message}");
        assert!(!message.contains("src/"), "{message}");
    }

    // The message names crates, never files.
    // Its crates are capped.
    #[test]
    fn the_outside_message_is_bounded_by_crates() {
        let root = Path::new("/w");
        let files: Vec<SourceFile> = (0..200)
            .map(|n| SourceFile {
                path: root.join(format!("c{}/src/f{n}.rs", n % 30)),
                language: crate::files::Language::Rust,
            })
            .collect();
        let mut outside: BTreeMap<Crate, Vec<&SourceFile>> = BTreeMap::new();
        for (n, file) in files.iter().enumerate() {
            let package = format!("c{:02}", n % 30);
            let manifest = root.join(format!("c{}/Cargo.toml", n % 30));
            outside.entry((package, manifest)).or_default().push(file);
        }
        let message = outside_message(root, &outside);
        assert!(message.contains("30 crate(s) outside"), "{message}");
        let named = message
            .lines()
            .filter(|line| line.ends_with("/Cargo.toml)"));
        assert_eq!(named.count(), crate::toolchain::NAMED_FILES, "{message}");
        assert!(message.contains("\nand 10 more crate(s)\n"), "{message}");
        assert!(!message.contains("src/"), "{message}");
    }

    // A run takes its own packages' test features only.
    // `--lib` needs a selected library.
    #[test]
    fn test_features_reach_the_selected_packages_tests() {
        let words = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let features = TestFeatures {
            by_package: [("a", "x"), ("b", "y")]
                .map(|(name, feature)| (name.to_owned(), words(&[feature])))
                .into(),
            libraries: ["b".to_owned()].into(),
        };
        let shipped = words(&["-p", "a", "--bins", "--examples"]);
        let tests = words(&["-p", "a", "--tests", "--benches", "--features", "a/x"]);
        assert_eq!(features.runs(&words(&["-p", "a"])), [shipped, tests]);
        let all = features.runs(&words(&["--workspace"]));
        assert_eq!(
            all[0],
            words(&["--workspace", "--lib", "--bins", "--examples"])
        );
        assert_eq!(all[1].last().map(String::as_str), Some("a/x,b/y"));
        let plain = words(&["-p", "c", "--all-targets"]);
        assert_eq!(features.runs(&words(&["-p", "c"])), [plain]);
    }

    #[test]
    fn parse_clippy_jsonl_extracts_diagnostics_for_filtered_files() {
        const META: RuleMeta = RuleMeta {
            id: "rust-no-unwrap",
            description: "no unwrap",
            remediation: "use ?",
            severity: Severity::Error,
            doc_url: None,
            categories: &[],
            skip_in_test_dir: false,
            skip_in_relaxed_dir: false,
        };
        let mut remap: FxHashMap<String, &'static RuleMeta> = FxHashMap::default();
        remap.insert("clippy::unwrap_used".to_string(), &META);

        let json = br#"{"reason":"compiler-message","message":{"message":"used unwrap","code":{"code":"clippy::unwrap_used"},"level":"warning","spans":[{"file_name":"/abs/src/main.rs","line_start":10,"column_start":5,"is_primary":true}]}}
{"reason":"build-finished","success":true}"#;

        let mut filter = FxHashSet::default();
        filter.insert(PathBuf::from("/abs/src/main.rs"));

        let diagnostics = parse_clippy_jsonl(json, Path::new("/abs"), &filter, &remap).unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].rule_id, "rust-no-unwrap");
        assert_eq!(diagnostics[0].line, 10);
        assert_eq!(diagnostics[0].column, 5);
    }

    // A real file outside the filter is not judged.
    // A finding on no real file is refused by name.
    // So is one without a primary span.
    #[test]
    fn parse_clippy_jsonl_refuses_a_finding_on_no_real_file() {
        let remap: FxHashMap<String, &'static RuleMeta> = FxHashMap::default();
        let dir = tempfile::TempDir::new().unwrap();
        touch(dir.path(), &["src/other.rs"]);
        let message = |spans: &str| {
            format!(
                r#"{{"reason":"compiler-message","message":{{"message":"used unwrap","code":{{"code":"clippy::unwrap_used"}},"level":"warning","spans":[{spans}]}}}}"#
            )
        };
        let span = |file: &str| {
            format!(r#"{{"file_name":"{file}","line_start":3,"column_start":1,"is_primary":true}}"#)
        };
        let mut filter = FxHashSet::default();
        filter.insert(dir.path().join("src/wanted.rs"));
        let unjudged = message(&span("src/other.rs"));
        let found = parse_clippy_jsonl(unjudged.as_bytes(), dir.path(), &filter, &remap);
        assert!(found.unwrap().is_empty());
        for (spans, named) in [
            (span("x/lib.rs"), "x/lib.rs, line 3"),
            (String::new(), "no primary span"),
        ] {
            let lost = message(&spans);
            let err = parse_clippy_jsonl(lost.as_bytes(), dir.path(), &filter, &remap).unwrap_err();
            let text = format!("{err:#}");
            assert!(text.contains("clippy::unwrap_used"), "{text}");
            assert!(text.contains(named), "{text}");
        }
    }

    // cargo may pass a tool's raw bytes through.
    // The findings after them still count.
    #[test]
    fn a_line_that_is_not_utf8_does_not_end_the_stream() {
        let remap: FxHashMap<String, &'static RuleMeta> = FxHashMap::default();
        let mut json = b"\xff\xfe raw bytes\n".to_vec();
        json.extend_from_slice(br#"{"reason":"compiler-message","message":{"message":"needless borrow","code":{"code":"clippy::needless_borrow"},"level":"warning","spans":[{"file_name":"/abs/src/main.rs","line_start":4,"column_start":2,"is_primary":true}]}}"#);
        let mut filter = FxHashSet::default();
        filter.insert(PathBuf::from("/abs/src/main.rs"));
        let diagnostics = parse_clippy_jsonl(&json, Path::new("/abs"), &filter, &remap).unwrap();
        assert_eq!(diagnostics.len(), 1);
    }

    // A message line that fails to parse is refused.
    // Plain text, even raw bytes, is not a message.
    #[test]
    fn a_cargo_message_comply_cannot_read_is_refused_by_line() {
        let manifest = Path::new("/abs/Cargo.toml");
        let artifact: &[u8] = br#"{"reason":"compiler-artifact","package_id":"x"}"#;
        let plain: &[u8] = b"\xff\xfe a tool's raw bytes";
        let fine = [artifact, plain, b"{ not: json }"].join(&b'\n');
        assert!(refuse_unreadable_lines(&fine, manifest).is_ok());
        let drifted: &[u8] = br#"{"reason":"compiler-message","message":{"level":3}}"#;
        let raw: &[u8] = b"{\"reason\":\"compiler-message\",\"message\":{\xff";
        for bad in [drifted, raw] {
            let stdout = [artifact, bad].join(&b'\n');
            let err = refuse_unreadable_lines(&stdout, manifest).unwrap_err();
            let message = err.to_string();
            assert!(message.contains("line 2 "), "{message}");
            assert!(message.contains("/abs/Cargo.toml"), "{message}");
        }
    }

    // Newlines in manifest or dep-info paths forge lines.
    #[test]
    fn the_cargo_refusals_keep_each_path_on_one_line() {
        let forged = Path::new("/ws\nerror: forged/Cargo.toml");
        let drifted: &[u8] = br#"{"reason":"compiler-message","message":{"level":3}}"#;
        let unreadable = refuse_unreadable_lines(drifted, forged).unwrap_err();
        let dir = tempfile::TempDir::new().unwrap();
        let missing = dir.path().join("ws\nerror: forged.d");
        let unopened = dep_info_sources(dir.path(), &missing).unwrap_err();
        for err in [unreadable, unopened] {
            let message = format!("{err:#}");
            assert!(!message.contains("\nerror: forged"), "{message}");
            assert!(message.contains("ws\\nerror: forged"), "{message}");
        }
    }

    #[test]
    fn parse_clippy_jsonl_skips_non_compiler_messages() {
        let remap: FxHashMap<String, &'static RuleMeta> = FxHashMap::default();
        let filter: FxHashSet<PathBuf> = FxHashSet::default();
        let json = br#"{"reason":"build-finished","success":true}
{"reason":"compiler-artifact","package_id":"x"}"#;
        let diagnostics = parse_clippy_jsonl(json, Path::new("/abs"), &filter, &remap).unwrap();
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn parse_clippy_jsonl_passes_through_unbound_clippy_lints() {
        // Unbound, a `clippy::` lint keeps its raw id.
        let remap: FxHashMap<String, &'static RuleMeta> = FxHashMap::default();
        let json = br#"{"reason":"compiler-message","message":{"message":"needless borrow","code":{"code":"clippy::needless_borrow"},"level":"warning","spans":[{"file_name":"/abs/src/main.rs","line_start":4,"column_start":2,"is_primary":true}]}}"#;
        let mut filter = FxHashSet::default();
        filter.insert(PathBuf::from("/abs/src/main.rs"));

        let diagnostics = parse_clippy_jsonl(json, Path::new("/abs"), &filter, &remap).unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].rule_id, "clippy::needless_borrow");
        assert_eq!(diagnostics[0].message, "needless borrow");
        assert_eq!(diagnostics[0].severity, Severity::Error);
    }

    #[test]
    fn parse_clippy_jsonl_skips_unbound_rustc_warnings() {
        // `dead_code` is an unbound rustc lint, left to the compiler.
        let remap: FxHashMap<String, &'static RuleMeta> = FxHashMap::default();
        let json = br#"{"reason":"compiler-message","message":{"message":"function `foo` is never used","code":{"code":"dead_code"},"level":"warning","spans":[{"file_name":"/abs/src/main.rs","line_start":1,"column_start":1,"is_primary":true}]}}"#;
        let mut filter = FxHashSet::default();
        filter.insert(PathBuf::from("/abs/src/main.rs"));

        let diagnostics = parse_clippy_jsonl(json, Path::new("/abs"), &filter, &remap).unwrap();
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn parse_clippy_jsonl_appends_disallowed_reason() {
        let remap: FxHashMap<String, &'static RuleMeta> = FxHashMap::default();
        let json = br#"{"reason":"compiler-message","message":{"message":"use of a disallowed method `std::env::var`","code":{"code":"clippy::disallowed_methods"},"level":"warning","spans":[{"file_name":"/abs/src/main.rs","line_start":3,"column_start":5,"is_primary":true}],"children":[{"message":"read Config","level":"note","spans":[],"children":[]},{"message":"for further information visit https://rust-lang.github.io/rust-clippy","level":"help","spans":[],"children":[]},{"message":"`#[warn(clippy::disallowed_methods)]` on by default","level":"note","spans":[],"children":[]}]}}"#;
        let mut filter = FxHashSet::default();
        filter.insert(PathBuf::from("/abs/src/main.rs"));

        let diagnostics = parse_clippy_jsonl(json, Path::new("/abs"), &filter, &remap).unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0].message,
            "use of a disallowed method `std::env::var`: read Config"
        );
    }

    #[test]
    fn parse_clippy_jsonl_reports_a_span_once_across_targets() {
        let remap: FxHashMap<String, &'static RuleMeta> = FxHashMap::default();
        let line = r#"{"reason":"compiler-message","message":{"message":"length comparison to zero","code":{"code":"clippy::len_zero"},"level":"warning","spans":[{"file_name":"/abs/src/lib.rs","line_start":2,"column_start":8,"is_primary":true}]}}"#;
        let json = format!("{line}\n{line}\n");
        let mut filter = FxHashSet::default();
        filter.insert(PathBuf::from("/abs/src/lib.rs"));

        let diagnostics =
            parse_clippy_jsonl(json.as_bytes(), Path::new("/abs"), &filter, &remap).unwrap();
        assert_eq!(diagnostics.len(), 1);
    }
}
