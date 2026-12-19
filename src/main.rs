//! comply — your code will comply.
//!
//! Enforces coding-standards rules via syntactic analysis. Dispatches to oxlint
//! for TS/JS linting, applies custom tree-sitter rules in-process, and unifies
//! all output into ESLint-like format with remediation messages.
//!
//! Pipeline overview:
//! 1. Parse CLI args → ScanMode (which files to lint).
//! 2. Discover files via filesystem walk or git diff.
//! 3. For TS/JS files: invoke oxlint subprocess (required) AND apply
//!    custom tree-sitter rules. The two passes are complementary —
//!    oxlint catches type/style issues, custom rules catch architecture issues.
//! 4. For Rust files: apply custom rules only (clippy integration is v2).
//! 5. Apply comply-ignore suppressions across every discovered file.
//! 6. Format diagnostics, print, exit 0/1/2.

mod cargo_shear;
mod catalog;
mod changed_lines;
mod cli;
mod clippy;
mod clone_detection;
mod comment_duplicate_detection;
mod config;
mod cross_file_cache;
mod diagnostic;
mod engine;
mod explain;
mod files;
mod fix;
mod frameworks;
mod function_duplicate_detection;
mod icu;
mod ignore_comments;
mod list;
mod lsp;
mod output;
mod oxc_helpers;
mod oxlint;
mod oxlint_config;
mod parsing;
mod partial_scan;
mod project;
mod rules;
mod runner_helpers;
mod telemetry;
mod toolchain;
mod tui;
mod typeaware;

use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;
use std::io::IsTerminal;
use std::num::NonZeroUsize;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use cli::{Cli, Command, ConfigAction, ScanMode};
use config::Config;
use cross_file_cache::Detector;
use diagnostic::Diagnostic;
use files::{Language, SourceFile};

/// The whole pipeline is allocation-heavy and massively parallel (one
/// arena + AST + diagnostic buffers per file across every rayon worker).
/// mimalloc's per-thread heaps cut cross-thread allocator contention that
/// the system allocator serializes on, with no behavioural change.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const RAYON_WORKER_STACK_SIZE_BYTES: usize = 32 * 1024 * 1024;

// mimalloc's C entry points, linked in by the `mimalloc` crate.
unsafe extern "C" {
    fn mi_malloc(size: usize) -> *mut std::ffi::c_void;
    fn mi_calloc(count: usize, size: usize) -> *mut std::ffi::c_void;
    fn mi_realloc(ptr: *mut std::ffi::c_void, size: usize) -> *mut std::ffi::c_void;
    fn mi_free(ptr: *mut std::ffi::c_void);
}

/// Routes tree-sitter's C allocations to mimalloc.
/// The Rust side already allocates through mimalloc.
fn use_mimalloc_for_tree_sitter() {
    // SAFETY: called first in `main`, before any thread starts.
    // No tree-sitter allocation exists yet to cross allocators.
    // Keep it ahead of the rayon pool and every `Parser`.
    unsafe {
        tree_sitter::set_allocator(
            Some(mi_malloc),
            Some(mi_calloc),
            Some(mi_realloc),
            Some(mi_free),
        );
    }
}

fn main() -> ExitCode {
    use_mimalloc_for_tree_sitter();
    match run() {
        Ok(true) => ExitCode::from(1),  // violations found
        Ok(false) => ExitCode::from(0), // clean
        Err(e) => {
            eprintln!("{}", failure_message(&e));
            ExitCode::from(2)
        }
    }
}

/// Build comply's worker pool, sized to `jobs`.
/// `jobs` also caps every child through env vars.
fn cap_parallelism(jobs: Option<NonZeroUsize>) -> Result<()> {
    let mut pool = rayon::ThreadPoolBuilder::new().stack_size(RAYON_WORKER_STACK_SIZE_BYTES);
    if let Some(n) = jobs {
        let count = n.to_string();
        // SAFETY: called before comply spawns any thread.
        unsafe {
            std::env::set_var("GOMAXPROCS", &count);
            std::env::set_var("RAYON_NUM_THREADS", &count);
            std::env::set_var("CARGO_BUILD_JOBS", &count);
        }
        pool = pool.num_threads(n.get());
    }
    pool.build_global()
        .context("failed to start comply's worker pool")
}

/// The stderr text for a failed run.
///
/// A missing or unusable mandatory toolchain is a condition comply diagnosed on
/// purpose and knows the remedy for, so it gets that remedy. Anything else is
/// unexpected and asks for a bug report.
fn failure_message(e: &anyhow::Error) -> String {
    match e
        .chain()
        .find_map(|cause| cause.downcast_ref::<toolchain::ToolchainError>())
    {
        Some(gap) => format!("comply: {gap}"),
        None => format!(
            "comply: crashed unexpectedly: {e:#}\n\
             Re-run with RUST_BACKTRACE=1 and report at https://github.com/rbaumier/comply/issues"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::{Language, SourceFile};

    #[test]
    fn rayon_worker_stack_size_covers_deep_project_walks() {
        const { assert!(RAYON_WORKER_STACK_SIZE_BYTES >= 32 * 1024 * 1024) };
    }

    #[test]
    fn worker_pool_build_error_surfaces_issue_8702() {
        let _ = cap_parallelism(None);
        let err = cap_parallelism(None).expect_err("the global pool builds once per process");
        assert!(format!("{err:#}").contains("worker pool"), "{err:#}");
    }

    #[test]
    fn timings_oxlint_line_names_the_type_aware_backend() {
        let mut timings = Timings {
            type_aware_backend: Some(oxlint::TypeAwareBackend {
                name: "tsrs-lint",
                path: "/proj/node_modules/.bin/tsrs-lint".into(),
                version: "7.1.0-rc.4".to_owned(),
            }),
            ..Timings::default()
        };
        assert!(
            oxlint_timing_line(&timings).ends_with("(type-aware: tsrs-lint 7.1.0-rc.4)"),
            "{}",
            oxlint_timing_line(&timings)
        );
        timings.type_aware_backend = None;
        assert!(!oxlint_timing_line(&timings).contains('('));
    }

    fn write_ts(dir: &tempfile::TempDir, name: &str, content: &str) -> SourceFile {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        SourceFile {
            path,
            language: Language::TypeScript,
        }
    }

    #[test]
    fn cross_file_cache_keys_on_the_partial_project_or_the_scanned_dir() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_ts(&dir, "a.ts", "export const a = 1;\n");
        let project = std::path::Path::new("project");
        assert_eq!(
            cross_file_cache_root(None, Some(dir.path())),
            Some(dir.path())
        );
        assert_eq!(cross_file_cache_root(None, Some(&file.path)), None);
        assert_eq!(cross_file_cache_root(Some(project), None), Some(project));
        assert_eq!(cross_file_cache_root(None, None), None);
    }

    #[test]
    fn rules_subcommand_recognizes_all_rule_families() {
        // A real engine rule — whichever the registry lists first.
        assert!(is_known_rule_id(rules::all_rule_defs()[0].meta.id));
        // In-process cross-file detectors.
        assert!(is_known_rule_id(clone_detection::RULE_ID));
        assert!(is_known_rule_id(comment_duplicate_detection::RULE_ID));
        // Cargo subprocess detectors (absent from `all_rule_defs`).
        assert!(is_known_rule_id(cargo_shear::RULE_ID));
        // Unknown IDs are still rejected so the subcommand keeps erroring on typos.
        assert!(!is_known_rule_id("not-a-real-rule"));
    }

    #[test]
    fn subprocess_routing_special_cases_standalone_rules() {
        // Cargo-backed rules live outside the engine and need a subprocess,
        // so `comply rules` must route them through the full pipeline.
        assert!(rule_requires_subprocess(cargo_shear::RULE_ID));
        // In-process cross-file detectors run on the fast path instead.
        assert!(!rule_requires_subprocess(clone_detection::RULE_ID));
        assert!(!rule_requires_subprocess(
            comment_duplicate_detection::RULE_ID
        ));
    }

    /// The full run drives the type-aware toolchain only for the rules that are
    /// still on: a project whose config disables every type-aware rule must not
    /// pay the TypeScript program build — nor fail on a toolchain it no longer
    /// needs.
    #[test]
    fn type_aware_gate_follows_the_enabled_rule_set() {
        let dir = tempfile::tempdir().unwrap();
        let ts = vec![write_ts(&dir, "a.ts", "export const a = 1;\n")];

        let stock = Config::load_from(dir.path()).unwrap();
        assert!(
            type_aware_rules_active(&ts, &stock),
            "the stock config keeps type-aware rules enabled"
        );

        let mut disable_all = String::new();
        let mut seen = FxHashSet::default();
        for def in rules::all_rule_defs()
            .iter()
            .filter(|r| def_needs_type_aware(r))
        {
            if seen.insert(def.meta.id) {
                disable_all.push_str(&format!("[rules.\"{}\"]\ndisabled = true\n", def.meta.id));
            }
        }
        assert!(!seen.is_empty(), "expected registered type-aware rules");
        std::fs::write(dir.path().join("comply.toml"), disable_all).unwrap();

        let opted_out = Config::load_from(dir.path()).unwrap();
        assert!(
            !type_aware_rules_active(&ts, &opted_out),
            "no type-aware rule left enabled must not drive the sidecar"
        );
    }

    // ── failure reporting (#8109) ───────────────────────────────────────────

    fn checker_api_missing() -> anyhow::Error {
        toolchain::ToolchainError::Missing {
            what: "type-aware analysis needs a TypeScript 7 checker API, but neither \
                   tsrs >= 7.1 nor any of typescript >= 7, @typescript/native or \
                   @typescript/native-preview could be resolved from the project"
                .to_owned(),
            install_cmd: "npm install -g tsrs, or npm install --save-dev typescript@^7"
                .to_owned(),
        }
        .into()
    }

    /// A mandatory toolchain comply asked for and did not get is not a crash:
    /// the user gets the install command, not a bug-report banner.
    #[test]
    fn a_toolchain_gap_reports_the_install_command() {
        let msg = failure_message(&checker_api_missing());
        assert_eq!(
            msg,
            "comply: type-aware analysis needs a TypeScript 7 checker API, but neither \
             tsrs >= 7.1 nor any of typescript >= 7, @typescript/native or \
             @typescript/native-preview could be resolved from the project.\n\
             Install it with: npm install -g tsrs, or npm install --save-dev typescript@^7"
        );
        assert!(!msg.contains("crashed unexpectedly"), "{msg}");
        assert!(!msg.contains("github.com/rbaumier/comply/issues"), "{msg}");
    }

    /// The gap is recognised through whatever context the pipeline added on the
    /// way up, so a future `.context(..)` cannot silently restore the banner.
    #[test]
    fn a_toolchain_gap_is_recognised_under_added_context() {
        use anyhow::Context;
        let wrapped = Err::<(), _>(checker_api_missing())
            .context("failed to lint TypeScript")
            .unwrap_err();
        assert!(
            failure_message(&wrapped).starts_with("comply: type-aware analysis needs"),
            "{wrapped:#}"
        );
    }

    /// Anything comply did not diagnose on purpose still asks for a bug report.
    #[test]
    fn an_unexpected_failure_still_asks_for_a_bug_report() {
        let msg = failure_message(&anyhow::anyhow!("boom"));
        assert!(
            msg.starts_with("comply: crashed unexpectedly: boom"),
            "{msg}"
        );
        assert!(
            msg.contains("https://github.com/rbaumier/comply/issues"),
            "{msg}"
        );
    }

    /// No TypeScript file means no program to resolve, whatever the config says.
    #[test]
    fn type_aware_gate_off_without_typescript_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lib.rs");
        std::fs::write(&path, "pub fn f() {}\n").unwrap();
        let rs = vec![SourceFile {
            path,
            language: Language::Rust,
        }];
        let config = Config::load_from(dir.path()).unwrap();
        assert!(!type_aware_rules_active(&rs, &config));
    }

    #[test]
    fn run_cross_file_rules_dispatches_only_requested_detectors() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_ts(
            &dir,
            "a.ts",
            "// Defaults derived from the canonical schema definition and kept in sync \
             with the database migration layer manually.\nexport const a = 1;\n",
        );
        let b = write_ts(
            &dir,
            "b.ts",
            "// Defaults derived from the canonical schema definition and kept in sync \
             with the database migration layer by hand.\nexport const b = 2;\n",
        );
        let cfg = Config::default();
        let requested = vec![comment_duplicate_detection::RULE_ID.to_string()];

        let diags = run_cross_file_rules(&requested, &[&a, &b], &cfg);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].rule_id, comment_duplicate_detection::RULE_ID);

        // A detector not named in the filter is not dispatched.
        let unrelated = vec!["boolean-naming".to_string()];
        assert!(run_cross_file_rules(&unrelated, &[&a, &b], &cfg).is_empty());

        // Cross-file detectors need at least two files.
        assert!(run_cross_file_rules(&requested, &[&a], &cfg).is_empty());
    }

    fn barrel_diagnostic(path: &std::path::Path) -> Diagnostic {
        Diagnostic {
            path: std::sync::Arc::from(path),
            line: 1,
            column: 1,
            rule_id: "oxc/no-barrel-file".into(),
            message: "Barrel file detected".into(),
            severity: crate::diagnostic::Severity::Error,
            span: None,
        }
    }

    #[test]
    fn no_barrel_file_exempts_component_library_index_entry_issue_4727() {
        // Regression for issue #4727 (element-plus): a component package's
        // `index.ts` is its intentional public-API barrel — consumers import
        // `{ ElTabs } from 'element-plus/components/tabs'` — not an accidental
        // re-export hub. The delegated oxlint diagnostic must be dropped.
        let project = crate::project::ProjectCtx::empty();
        let path = std::path::Path::new("packages/components/tabs/index.ts");
        assert!(is_exempt_barrel_entry_point(
            &barrel_diagnostic(path),
            &project
        ));
    }

    #[test]
    fn no_barrel_file_still_flags_non_index_accidental_barrel() {
        // Negative space: a non-`index` re-export hub with no declared exports
        // entry remains an internal indirection and stays flagged.
        let project = crate::project::ProjectCtx::empty();
        let path = std::path::Path::new("src/utils/all.ts");
        assert!(!is_exempt_barrel_entry_point(
            &barrel_diagnostic(path),
            &project
        ));
    }

    #[test]
    fn no_barrel_file_exempts_declared_exports_entry_issue_4727() {
        // A non-`index` file declared as a package `exports` subpath is a
        // published entry point, so the delegated diagnostic is dropped too.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name":"el","exports":{".":"./dist/index.js","./components":"./dist/components.js"}}"#,
        )
        .unwrap();
        let project = crate::project::ProjectCtx::empty();
        let path = dir.path().join("src/components.ts");
        assert!(is_exempt_barrel_entry_point(
            &barrel_diagnostic(&path),
            &project
        ));
    }

    #[test]
    fn barrel_exemption_ignores_other_rule_ids() {
        // The exemption is scoped to `oxc/no-barrel-file`; an unrelated rule on
        // an `index.ts` is untouched.
        let project = crate::project::ProjectCtx::empty();
        let mut d = barrel_diagnostic(std::path::Path::new("packages/x/index.ts"));
        d.rule_id = "oxc/no-accumulating-spread".into();
        assert!(!is_exempt_barrel_entry_point(&d, &project));
    }
}

/// Dispatch on the top-level subcommand. Default = lint.
fn run() -> Result<bool> {
    let cli = Cli::parse();
    cap_parallelism(cli.jobs)?;
    if cli.tui && cli.command.is_some() {
        eprintln!("warning: --tui is ignored when a subcommand is specified");
    }
    match cli.command {
        Some(Command::Explain { ref rule_id }) => {
            explain::run(rule_id)?;
            Ok(false)
        }
        Some(Command::List { should_emit_json }) => {
            list::run(should_emit_json)?;
            Ok(false)
        }
        Some(Command::Catalog { should_emit_json }) => {
            catalog::run(should_emit_json)?;
            Ok(false)
        }
        Some(Command::Rules {
            ref rule_ids,
            should_emit_json,
            ref path,
        }) => {
            let filter: Vec<String> = rule_ids
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if filter.is_empty() {
                eprintln!("comply: no rule IDs provided");
                return Ok(true);
            }
            let unknown: Vec<&str> = filter
                .iter()
                .filter(|id| !is_known_rule_id(id))
                .map(String::as_str)
                .collect();
            if !unknown.is_empty() {
                eprintln!(
                    "comply: unknown rule(s): {}\n\
                     Run `comply list` to see all available rule IDs.",
                    unknown.join(", ")
                );
                return Ok(true);
            }
            lint_with_rules(
                &filter,
                path.clone()
                    .unwrap_or_else(|| std::path::PathBuf::from(".")),
                should_emit_json,
            )
        }
        Some(Command::Config { ref action }) => {
            run_config_action(action)?;
            Ok(false)
        }
        Some(Command::ReportFp {
            ref rule_id,
            ref location,
            ref reason,
            ref model,
        }) => {
            telemetry::report_false_positive(rule_id, location, reason.as_deref(), model.as_deref())
        }
        Some(Command::Stats { should_emit_json }) => {
            telemetry::run_stats(should_emit_json)?;
            Ok(false)
        }
        Some(Command::Lsp) => {
            // Spin up a small tokio runtime for the LSP server.
            // Comply itself is sync; we don't pay the runtime cost
            // unless the user actually starts the LSP.
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| anyhow::anyhow!("failed to start tokio runtime: {e}"))?;
            runtime.block_on(lsp::run());
            Ok(false)
        }
        None => lint_project(&cli),
    }
}

/// Handle `comply config init` and `comply config print`.
fn run_config_action(action: &ConfigAction) -> Result<()> {
    match action {
        ConfigAction::Init { force } => {
            let cwd = std::env::current_dir()?;
            let target = cwd.join(config::CONFIG_FILE_NAME);
            if target.exists() && !force {
                eprintln!(
                    "comply: {} already exists — pass --force to overwrite",
                    target.display()
                );
                return Ok(());
            }
            std::fs::write(&target, Config::print_default_toml())?;
            println!("comply: wrote {}", target.display());
        }
        ConfigAction::Print => {
            print!("{}", Config::print_default_toml());
        }
    }
    Ok(())
}

/// Per-phase wall-clock collected when `--timings` is set.
///
/// Dev-only instrumentation — lets us see exactly which subprocess or
/// in-process phase dominates a given run before touching optimization.
/// All fields default to `Duration::ZERO` so unused phases (e.g. no Rust
/// files → clippy unused) render as `0ms`.
/// Phases overlap, so the breakdown is not additive.
/// `clippy` and `cargo_shear` start before the prepass.
/// Their durations include the `--version` probe.
#[derive(Default, Debug)]
struct Timings {
    discovery: Duration,
    config: Duration,
    fix: Duration,
    prepass: Duration,
    project_index: Duration,
    oxlint: Duration,
    engine_ts: Duration,
    type_aware: Duration,
    type_aware_backend: Option<oxlint::TypeAwareBackend>,
    clippy: Duration,
    cargo_shear: Duration,
    engine_rs: Duration,
    engine_vue: Duration,
    clones: Duration,
    post: Duration,
    total: Duration,
}

fn fmt_ms(d: Duration) -> String {
    format!("{:>7.1}ms", d.as_secs_f64() * 1000.0)
}

fn print_timings(t: &Timings) {
    eprintln!("comply: timings breakdown");
    eprintln!("  discovery     {}", fmt_ms(t.discovery));
    eprintln!("  config        {}", fmt_ms(t.config));
    if t.fix > Duration::ZERO {
        eprintln!("  fix           {}", fmt_ms(t.fix));
    }
    eprintln!("  prepass       {}", fmt_ms(t.prepass));
    eprintln!("  project index {}", fmt_ms(t.project_index));
    eprintln!("  -- typescript --");
    eprintln!("{}", oxlint_timing_line(t));
    eprintln!("  engine (ts)   {}", fmt_ms(t.engine_ts));
    if t.type_aware > Duration::ZERO {
        eprintln!("  type-aware    {}", fmt_ms(t.type_aware));
    }
    eprintln!("  -- rust --");
    eprintln!("  clippy        {}", fmt_ms(t.clippy));
    eprintln!("  cargo-shear   {}", fmt_ms(t.cargo_shear));
    eprintln!("  engine (rs)   {}", fmt_ms(t.engine_rs));
    eprintln!("  -- vue --");
    eprintln!("  engine (vue)  {}", fmt_ms(t.engine_vue));
    eprintln!("  -- cross-file --");
    eprintln!("  clones        {}", fmt_ms(t.clones));
    eprintln!("  post-filter   {}", fmt_ms(t.post));
    eprintln!("  -----");
    eprintln!("  TOTAL         {}", fmt_ms(t.total));
}

fn oxlint_timing_line(t: &Timings) -> String {
    let line = format!("  oxlint        {}", fmt_ms(t.oxlint));
    match &t.type_aware_backend {
        Some(backend) => format!("{line} (type-aware: {} {})", backend.name, backend.version),
        None => line,
    }
}

/// Cargo-backed subprocess detectors, absent from `all_rule_defs()`.
/// Producing them requires shelling out to cargo, so a `comply rules` filter
/// naming one routes through the full `collect_all_diagnostics` pipeline.
const CARGO_SUBPROCESS_RULE_IDS: &[&str] = &[cargo_shear::RULE_ID];

/// Whether `id` names a rule comply can emit — an engine rule, an in-process
/// cross-file detector, or a subprocess-backed rule.
pub(crate) fn is_known_rule_id(id: &str) -> bool {
    rules::all_rule_defs().iter().any(|r| r.meta.id == id)
        || CARGO_SUBPROCESS_RULE_IDS.contains(&id)
}

/// Whether producing `id` requires an external subprocess (oxlint, clippy,
/// tsgolint, tsc, cargo-shear). The in-process engine returns
/// nothing for these backends, so `comply rules` must run the full pipeline.
fn rule_requires_subprocess(id: &str) -> bool {
    use crate::rules::backend::Backend;
    CARGO_SUBPROCESS_RULE_IDS.contains(&id)
        || rules::all_rule_defs().iter().any(|r| {
            r.meta.id == id
                && r.backends.iter().any(|(_, b)| {
                    matches!(
                        b,
                        Backend::Oxlint { .. }
                            | Backend::Clippy { .. }
                            | Backend::Tsc { .. }
                            | Backend::Tsgolint { .. }
                            | Backend::TypeAware
                    )
                })
        })
}

/// Whether `def` is enforced through a type-aware backend — a rule delegated to
/// tsgolint or one of comply's own sidecar rules. Both need a resolved
/// TypeScript program, so both hang off the same toolchain.
fn def_needs_type_aware(def: &rules::RuleDef) -> bool {
    use crate::rules::backend::Backend;
    def.backends
        .iter()
        .any(|(_, b)| matches!(b, Backend::Tsgolint { .. } | Backend::TypeAware))
}

/// Whether `id` is enforced through the type-aware sidecar (tsgolint / the
/// type-aware backend), which the full pipeline only runs when asked.
fn rule_requires_type_aware(id: &str) -> bool {
    rules::all_rule_defs()
        .iter()
        .any(|r| r.meta.id == id && def_needs_type_aware(r))
}

/// Whether this run needs a resolved TypeScript program: true when at least one
/// type-aware rule is still enabled on at least one TypeScript file once the
/// project's config has been applied. A project that disables them all pays
/// neither the program build nor the toolchain it requires.
fn type_aware_rules_active(discovered: &[SourceFile], config: &Config) -> bool {
    let ts: Vec<&SourceFile> = discovered
        .iter()
        .filter(|f| f.language.is_typescript_family())
        .collect();
    if ts.is_empty() {
        return false;
    }
    rules::all_rule_defs()
        .iter()
        .filter(|r| def_needs_type_aware(r))
        .any(|r| {
            ts.iter()
                .any(|f| config.is_rule_enabled(r.meta.id, &f.path))
        })
}

/// Run the in-process cross-file detectors named in `filter`. They need the
/// full file set (≥2 files) and live outside the engine, so they are
/// dispatched here rather than through `engine::lint_files_with_project`.
fn run_cross_file_rules(
    filter: &[String],
    files: &[&SourceFile],
    config: &Config,
) -> Vec<Diagnostic> {
    let wants = |id: &str| filter.iter().any(|f| f.as_str() == id);
    let mut out = Vec::new();
    if files.len() >= 2 {
        if wants(clone_detection::RULE_ID) {
            out.extend(cross_file_cache::lint_files::<clone_detection::Pass>(
                files,
                &[],
                config,
                None,
            ));
        }
        if wants(comment_duplicate_detection::RULE_ID) {
            out.extend(cross_file_cache::lint_files::<
                comment_duplicate_detection::Pass,
            >(files, &[], config, None));
        }
        if wants(function_duplicate_detection::RULE_ID) {
            out.extend(cross_file_cache::lint_files::<
                function_duplicate_detection::Pass,
            >(files, &[], config, None));
        }
    }
    out
}

/// Lint only the rules whose IDs are in `filter`.
///
/// In-process rules (engine rules plus the `no-clones` / `no-duplicate-comments`
/// cross-file detectors) run through the filtered engine and a direct
/// cross-file dispatch, keeping per-rule runs fast. When the filter names a
/// subprocess-backed rule (oxlint, clippy, tsgolint, cargo-shear) the full
/// pipeline runs and the result is narrowed to the
/// requested rules afterwards.
fn lint_with_rules(
    filter: &[String],
    path: std::path::PathBuf,
    should_emit_json: bool,
) -> Result<bool> {
    let discovered = files::discover(&cli::ScanMode::All(path.clone()))?;
    if discovered.is_empty() {
        if should_emit_json {
            println!("[]");
        } else {
            println!("comply: no files to lint");
        }
        return Ok(false);
    }

    let config_anchor = discovered
        .first()
        .and_then(|f| f.path.parent())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let config = Config::load_from(&config_anchor)?;

    let (diagnostics, clean_files) = if filter.iter().any(|id| rule_requires_subprocess(id)) {
        let type_aware = filter.iter().any(|id| rule_requires_type_aware(id));
        let mut timings = Timings::default();
        collect_all_diagnostics(
            &discovered,
            &config,
            &mut timings,
            type_aware,
            None,
            &BTreeSet::new(),
            Some(&path),
        )?
    } else {
        let all_refs: Vec<&SourceFile> = discovered.iter().collect();
        let project = std::sync::Arc::new(crate::project::ProjectCtx::load(&all_refs, &config));
        let mut diags =
            engine::lint_files_with_project(&all_refs, &config, &project, Some(filter))?;
        diags.extend(run_cross_file_rules(filter, &all_refs, &config));
        (diags, project.clean_files_snapshot())
    };

    // The full-pipeline branch emits every rule; narrow to what was requested.
    let requested: Vec<Diagnostic> = diagnostics
        .into_iter()
        .filter(|d| filter.iter().any(|id| id.as_str() == d.rule_id.as_ref()))
        .collect();

    let after_overrides = apply_config_filters(requested, &config);
    let after_suppressions =
        ignore_comments::apply_to_all(after_overrides, &discovered, &clean_files);
    let has_violations = !after_suppressions.is_empty();

    if should_emit_json {
        report_diagnostics_json(&after_suppressions)?;
    } else {
        report_diagnostics(&after_suppressions);
    }
    Ok(has_violations)
}

/// Top-level lint orchestrator. Returns `true` if any violation was reported.
fn lint_project(cli: &Cli) -> Result<bool> {
    let mut timings = Timings::default();
    let t_total = Instant::now();

    // Git scan modes run git, the project walk and every cache key from the
    // cwd, so `PATH` must become the cwd or the diff is the wrong repository's.
    if let Some(dir) = cli.path.as_ref().filter(|_| cli.is_partial_scan()) {
        std::env::set_current_dir(dir)
            .with_context(|| format!("cannot scan git changes in {}", dir.display()))?;
    }
    let mode = cli.scan_mode();
    let t_discovery = Instant::now();
    let discovered = files::discover(&mode)?;
    timings.discovery = t_discovery.elapsed();
    let partial = partial_scan::PartialScan::new(&mode);
    let extra_shear_roots = match &partial {
        Some(scan) => scan.shear_roots(&discovered, &files::deleted_paths(&mode)?),
        None => BTreeSet::new(),
    };

    // A change that only deletes Rust files still runs cargo-shear: a
    // dependency the deleted code used may now be unused.
    if discovered.is_empty() && extra_shear_roots.is_empty() {
        if !cli.should_emit_json {
            println!("comply: no files to lint");
        } else {
            println!("[]");
        }
        timings.total = t_total.elapsed();
        if cli.timings {
            print_timings(&timings);
        }
        return Ok(false);
    }

    // Look for `comply.toml` starting from the first discovered file's
    // directory rather than from `cwd`. This makes `comply some/path/x.ts`
    // pick up `some/path/comply.toml` (or a parent's) without requiring
    // the user to `cd` into the project first.
    let t_config = Instant::now();
    let config_anchor = discovered
        .first()
        .and_then(|f| f.path.parent())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let config = Config::load_from(&config_anchor)?;
    timings.config = t_config.elapsed();

    // --fix runs the upstream fixers (oxlint --fix, cargo clippy
    // --fix) over the discovered files BEFORE the lint pass. After
    // the editors finish, comply re-reads the files via the normal
    // pipeline so the user sees what's left — typically the
    // architectural diagnostics no fixer can address.
    if cli.fix {
        let t_fix = Instant::now();
        let runs = fix::apply_fixes(&discovered, &config)?;
        timings.fix = t_fix.elapsed();
        eprintln!("comply: ran {runs} fixer(s); re-linting");
    }

    let (diagnostics, clean_files) = collect_all_diagnostics(
        &discovered,
        &config,
        &mut timings,
        type_aware_rules_active(&discovered, &config),
        partial.as_ref(),
        &extra_shear_roots,
        match &mode {
            ScanMode::All(path) => Some(path.as_path()),
            _ => None,
        },
    )?;

    let t_post = Instant::now();
    let after_overrides = apply_config_filters(diagnostics, &config);
    let mut after_suppressions =
        ignore_comments::apply_to_all(after_overrides, &discovered, &clean_files);
    // Paths stay as discovered unless `--diff-only` makes them repo-relative.
    let mut paths_root = std::path::PathBuf::new();
    if cli.diff_only {
        let changed = changed_lines::changed_lines(&mode)?;
        paths_root = changed_lines::git_repo_root().unwrap_or(paths_root);
        for diag in &mut after_suppressions {
            let normalised = changed_lines::normalise_path(diag.path.as_ref(), &paths_root);
            diag.path = std::sync::Arc::from(normalised);
        }
        changed_lines::retain_in_diff(&mut after_suppressions, &changed);
    }
    if cli.fix {
        let rewritten = fix::rewrite_copy(&mut after_suppressions, &paths_root);
        eprintln!("comply: rewrote {rewritten} copy finding(s)");
    }
    timings.post = t_post.elapsed();

    let has_violations = !after_suppressions.is_empty();

    // Total is taken before the output step.
    // The TUI blocks until the user quits, not lint time.
    // Telemetry is best-effort: a failure only warns.
    timings.total = t_total.elapsed();
    if let Err(e) = telemetry::record_run(&after_suppressions, discovered.len(), timings.total) {
        eprintln!("comply: telemetry write failed: {e:#}");
    }

    if cli.tui {
        if !std::io::stdout().is_terminal() {
            eprintln!("comply: --tui requires an interactive terminal");
            std::process::exit(2);
        }
        if has_violations {
            let paths: FxHashSet<&std::path::Path> =
                after_suppressions.iter().map(|d| d.path.as_ref()).collect();
            let sources: FxHashMap<std::sync::Arc<std::path::Path>, String> = paths
                .into_iter()
                .map(|p| {
                    let content = std::fs::read_to_string(p).unwrap_or_default();
                    (std::sync::Arc::from(p), content)
                })
                .collect();
            let display_root = match &mode {
                ScanMode::All(path) => {
                    if path.is_file() {
                        path.parent().unwrap_or(path).to_path_buf()
                    } else {
                        path.clone()
                    }
                }
                _ => std::env::current_dir().unwrap_or_default(),
            };
            tui::run(after_suppressions, sources, display_root, config.theme())?;
        } else {
            println!("comply: all clear");
        }
    } else if cli.should_emit_json {
        report_diagnostics_json(&after_suppressions)?;
    } else {
        report_diagnostics(&after_suppressions);
    }
    if cli.timings {
        print_timings(&timings);
    }
    Ok(has_violations)
}

/// True when an `oxc/no-barrel-file` diagnostic targets a legitimate public-API
/// entry point that should not be flagged. The delegated oxlint rule scores a
/// re-export hub by its transitive module count, but an `index.*` file or a
/// declared package `exports` entry is the intentional surface consumers import
/// — the barrel is the contract, not an accidental performance hazard. This
/// mirrors the native `avoid-barrel-files` exemption so the two barrel rules
/// agree; accidental deep re-export barrels in non-entry modules stay flagged.
fn is_exempt_barrel_entry_point(
    diagnostic: &Diagnostic,
    project: &crate::project::ProjectCtx,
) -> bool {
    if diagnostic.rule_id.as_ref() != "oxc/no-barrel-file" {
        return false;
    }
    diagnostic.path.file_stem().and_then(|s| s.to_str()) == Some("index")
        || project.is_declared_entry_barrel(diagnostic.path.as_ref())
}

/// The dir whose cross-file cache a scan reads and writes: a partial scan's
/// project root, else a scanned dir. A one-file scan has nothing to reuse. A
/// full scan keys on its PATH, not on the enclosing project: a rewrite keeps
/// only the scanned files, so `comply src/` and `comply .` must not share.
fn cross_file_cache_root<'a>(
    project_root: Option<&'a std::path::Path>,
    scan_root: Option<&'a std::path::Path>,
) -> Option<&'a std::path::Path> {
    project_root.or(scan_root.filter(|path| path.is_dir()))
}

/// Apply every linter (oxlint + custom rules) and collect diagnostics.
/// `extra_shear_roots` are the workspaces cargo-shear checks beyond those of
/// the discovered `.rs` files. `scan_root` is the PATH of a full scan.
fn collect_all_diagnostics(
    discovered: &[SourceFile],
    config: &Config,
    timings: &mut Timings,
    type_aware: bool,
    partial: Option<&partial_scan::PartialScan>,
    extra_shear_roots: &BTreeSet<std::path::PathBuf>,
    scan_root: Option<&std::path::Path>,
) -> Result<(Vec<Diagnostic>, FxHashSet<std::path::PathBuf>)> {
    let by_lang = partition_by_language(discovered);
    let mut diagnostics = Vec::with_capacity(discovered.len());

    // In diff modes the discovered set only contains changed files.
    // Cross-file rules (unused-dependency, dead-export, unused-file) need
    // a complete import index, so walk the full project tree for the
    // ProjectCtx when running a partial scan. A scan that only deleted files
    // lints nothing, so it skips that walk.
    let project_root = partial
        .filter(|_| !discovered.is_empty())
        .map(|scan| scan.project_root(discovered.first().map(|f| f.path.as_path())));
    let full_project_files: Vec<SourceFile> = match &project_root {
        Some(root) => files::discover(&cli::ScanMode::All(root.clone()))?,
        None => Vec::new(),
    };
    let is_partial = partial.is_some();
    let discovered_refs: Vec<&SourceFile> = discovered.iter().collect();
    let index_refs: Vec<&SourceFile> = if is_partial {
        full_project_files.iter().collect()
    } else {
        discovered_refs.clone()
    };
    // The TS files a partial scan's changed types are compared against.
    let ts_reference = partition_by_language(&full_project_files).ts;
    // The subprocess backends read only their files and the config.
    // They run beside the prepass, the index and the engines.
    std::thread::scope(|scope| {
        let rust_backends = (!by_lang.rs.is_empty() || !extra_shear_roots.is_empty()).then(|| {
            RustBackends::spawn(scope, &by_lang.rs, extra_shear_roots, config, is_partial)
        });
        let ts_backends = (!by_lang.ts.is_empty()).then(|| {
            let project_root = crate::project::ProjectCtx::detect_root(&index_refs)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            TsBackends::spawn(
                scope,
                &by_lang.ts,
                &ts_reference,
                project_root,
                config,
                type_aware,
            )
        });
        let t_prepass = Instant::now();
        // One canonicalize per spelled path, shared by the linted/reference split,
        // the import index and the cache keys.
        let canonical = if is_partial {
            let union: Vec<&SourceFile> =
                index_refs.iter().chain(&discovered_refs).copied().collect();
            cross_file_cache::canonicalize_all(&union)
        } else {
            cross_file_cache::canonicalize_all(&index_refs)
        };
        let linted: Vec<std::path::PathBuf> = if is_partial {
            discovered
                .iter()
                .filter_map(|f| canonical.get(&f.path).cloned())
                .collect()
        } else {
            Vec::new()
        };
        // Unscanned project files: cross-file rules compare scanned code against them.
        let linted_set: FxHashSet<&std::path::Path> = linted.iter().map(|p| p.as_path()).collect();
        let reference: Vec<&SourceFile> = full_project_files
            .iter()
            .filter(|f| {
                canonical
                    .get(&f.path)
                    .is_none_or(|p| !linted_set.contains(p.as_path()))
            })
            .collect();

        let cache_dir = cross_file_cache_root(project_root.as_deref(), scan_root)
            .and_then(cross_file_cache::CacheDir::for_project);
        let clones_enabled =
            index_refs.len() >= 2 && !config.is_rule_globally_disabled(clone_detection::RULE_ID);
        let dup_comments_enabled = index_refs.len() >= 2
            && !config.is_rule_globally_disabled(comment_duplicate_detection::RULE_ID);
        let func_dups_enabled = index_refs.len() >= 2
            && !config.is_rule_globally_disabled(function_duplicate_detection::RULE_ID);

        // Every project-wide pass reads and parses a file once, in one prepass.
        // The passes load their caches side by side.
        let cache_dir = cache_dir.as_ref();
        let ((index_pass, clones), (dup_comments, func_dups)) = rayon::join(
            || {
                rayon::join(
                    || crate::project::import_index::IndexPass::new(&index_refs, cache_dir),
                    || {
                        clones_enabled.then(|| {
                            clone_detection::Pass::new(
                                &discovered_refs,
                                &reference,
                                config,
                                cache_dir,
                            )
                        })
                    },
                )
            },
            || {
                rayon::join(
                    || {
                        dup_comments_enabled.then(|| {
                            comment_duplicate_detection::Pass::new(
                                &discovered_refs,
                                &reference,
                                config,
                                cache_dir,
                            )
                        })
                    },
                    || {
                        func_dups_enabled.then(|| {
                            function_duplicate_detection::Pass::new(
                                &discovered_refs,
                                &reference,
                                config,
                                cache_dir,
                            )
                        })
                    },
                )
            },
        );
        let mut consumers: Vec<&dyn cross_file_cache::Consumer> = vec![&index_pass];
        if let Some(pass) = &clones {
            consumers.push(pass);
        }
        if let Some(pass) = &dup_comments {
            consumers.push(pass);
        }
        if let Some(pass) = &func_dups {
            consumers.push(pass);
        }
        cross_file_cache::prepass(&consumers, &canonical);
        timings.prepass = t_prepass.elapsed();

        // The duplicate passes need no import index: their tails run beside the
        // index build and the language engines. The engine arm owns the project
        // and returns it so it escapes for the post-filtering passes below.
        let engine_work =
            || -> Result<(std::sync::Arc<crate::project::ProjectCtx>, Vec<Diagnostic>)> {
                let t_index = Instant::now();
                let index = index_pass.finish(&canonical);
                let project = std::sync::Arc::new(crate::project::ProjectCtx::load_with_index(
                    &index_refs,
                    config,
                    index,
                ));
                timings.project_index = t_index.elapsed();

                if is_partial {
                    project.set_linted_paths(linted.clone());
                }
                let ts_tail = ts_backends.map(|backends| backends.with_project(scope, &project));

                // One engine call per language keeps the per-call time budget.
                let lint = |files: &[&SourceFile]| -> PhaseOut {
                    if files.is_empty() {
                        return (Ok(Vec::new()), Duration::ZERO);
                    }
                    let t = Instant::now();
                    let diagnostics = engine::lint_files_with_project(files, config, &project, None);
                    (diagnostics, t.elapsed())
                };
                let (ts_res, engine_ts) = lint(&by_lang.ts);
                let (rs_res, engine_rs) = lint(&by_lang.rs);
                let (vue_res, engine_vue) = lint(&by_lang.vue);
                let (json_res, _) = lint(&by_lang.json);
                // Text/tree-sitter-only languages share the same engine entry point as
                // vue/json; the engine picks each rule by its declared `Language`.
                let bucket_results: Vec<Result<Vec<Diagnostic>>> = [
                    &by_lang.toml,
                    &by_lang.css,
                    &by_lang.yaml,
                    &by_lang.dockerfile,
                    &by_lang.sql,
                    &by_lang.nginx,
                ]
                .into_iter()
                .map(|bucket| lint(bucket).0)
                .collect();
                timings.engine_ts = engine_ts;
                timings.engine_rs = engine_rs;
                timings.engine_vue = engine_vue;

                let (oxlint_res, sidecar_res) = match ts_tail {
                    Some(tail) => {
                        let (oxlint_res, (sidecar_res, sidecar_dur)) = tail.join();
                        timings.type_aware = sidecar_dur;
                        let oxlint_res = oxlint_res.map(|run| {
                            timings.oxlint = run.elapsed;
                            timings.type_aware_backend = run.backend;
                            run.output
                        });
                        (oxlint_res, sidecar_res)
                    }
                    None => (Ok(Vec::new()), Ok(Vec::new())),
                };
                let (clippy_res, shear_res) = match rust_backends {
                    Some(backends) => {
                        let ((clippy_res, clippy_dur), (shear_res, shear_dur)) = backends.join();
                        timings.clippy = clippy_dur;
                        timings.cargo_shear = shear_dur;
                        (clippy_res, shear_res)
                    }
                    None => (Ok(Vec::new()), Ok(Vec::new())),
                };

                // This order is the output order and the error precedence.
                // A missing oxlint wins over a missing clippy.
                // A missing clippy wins over a missing cargo-shear.
                let mut diags = Vec::with_capacity(discovered.len());
                diags.extend(oxlint_res?);
                diags.extend(ts_res?);
                diags.extend(sidecar_res?);
                diags.extend(clippy_res?);
                diags.extend(shear_res?);
                diags.extend(rs_res?);
                diags.extend(vue_res?);
                diags.extend(json_res?);
                for bucket in bucket_results {
                    diags.extend(bucket?);
                }
                Ok((project, diags))
            };
        let clones_work = || -> (Vec<Diagnostic>, std::time::Duration) {
            let t = Instant::now();
            let diags = clones
                .map(clone_detection::Pass::finish)
                .unwrap_or_default();
            (diags, t.elapsed())
        };
        let dup_comments_work = || -> Vec<Diagnostic> {
            dup_comments
                .map(comment_duplicate_detection::Pass::finish)
                .unwrap_or_default()
        };
        let func_dups_work = || -> Vec<Diagnostic> {
            func_dups
                .map(function_duplicate_detection::Pass::finish)
                .unwrap_or_default()
        };

        let (engine_res, ((clone_diags, clones_elapsed), (dup_diags, func_dup_diags))) =
            rayon::join(engine_work, || {
                rayon::join(clones_work, || {
                    rayon::join(dup_comments_work, func_dups_work)
                })
            });
        let (project, engine_diags) = engine_res?;
        diagnostics.extend(engine_diags);
        let scanned: FxHashSet<&std::path::Path> =
            discovered.iter().map(|f| f.path.as_path()).collect();
        diagnostics.extend(
            clone_diags
                .into_iter()
                .chain(dup_diags)
                .chain(func_dup_diags)
                .filter(|d| scanned.contains(&*d.path)),
        );
        timings.clones = clones_elapsed;

        if project.has_framework("drizzle") {
            diagnostics.retain(|d| {
                !(d.rule_id.as_ref() == "oxc/no-barrel-file"
                    && d.path.file_name().is_some_and(|n| n == "schema.ts"))
            });
        }

        diagnostics.retain(|d| !is_exempt_barrel_entry_point(d, &project));

        let clean_files = project.clean_files_snapshot();
        Ok((diagnostics, clean_files))
    })
}

/// Drop subprocess diagnostics (oxlint, clippy) the user disabled: the
/// linter already ran its full set, so we filter the results by
/// `(rule_id, file_path)`. Tree-sitter rules are filtered upstream in the
/// engine, which knows the per-glob `disable = [...]` overrides.
fn apply_config_filters(mut diagnostics: Vec<Diagnostic>, config: &Config) -> Vec<Diagnostic> {
    diagnostics.retain(|d| config.is_rule_enabled(d.rule_id.as_ref(), d.path.as_ref()));
    diagnostics
}

/// Refuse the run when a linter comply delegates to is not installed.
/// These backends are not optional — skipping one would silently under-report
/// — so comply stops rather than report a false "clean".
fn require_linter(
    available: bool,
    missing_msg: &str,
    install_cmd: &str,
) -> Result<(), toolchain::ToolchainError> {
    if available {
        return Ok(());
    }
    Err(toolchain::ToolchainError::Missing {
        what: missing_msg.to_owned(),
        install_cmd: install_cmd.to_owned(),
    })
}

/// One backend's diagnostics and the wall-clock it took.
type PhaseOut = (Result<Vec<Diagnostic>>, Duration);

/// clippy and cargo-shear, each on its own thread.
struct RustBackends<'scope> {
    /// `None` when no `.rs` file is linted: clippy reports only on those.
    clippy: Option<std::thread::ScopedJoinHandle<'scope, PhaseOut>>,
    shear: std::thread::ScopedJoinHandle<'scope, PhaseOut>,
}

impl<'scope> RustBackends<'scope> {
    /// Start the subprocess backends: clippy on `rs_files`, cargo-shear on
    /// their workspaces plus `extra_shear_roots`.
    /// A missing linter refuses the run: it would under-report.
    /// OS threads: a rayon worker blocked on `cargo` slows the prepass.
    fn spawn(
        scope: &'scope std::thread::Scope<'scope, '_>,
        rs_files: &'scope [&'scope SourceFile],
        extra_shear_roots: &'scope BTreeSet<std::path::PathBuf>,
        config: &'scope Config,
        is_partial: bool,
    ) -> Self {
        let clippy = (!rs_files.is_empty()).then(|| {
            scope.spawn(move || {
                let t = Instant::now();
                let run = || -> Result<Vec<Diagnostic>> {
                    require_linter(
                        clippy::is_available(),
                        "cargo clippy is required to lint Rust but was not found",
                        "rustup component add clippy",
                    )?;
                    clippy::require_keep_going_support()?;
                    clippy::lint_files(rs_files, config, is_partial)
                };
                (run(), t.elapsed())
            })
        });
        let shear = scope.spawn(move || {
            let t = Instant::now();
            let run = || -> Result<Vec<Diagnostic>> {
                require_linter(
                    cargo_shear::is_available(),
                    "cargo shear is required to lint Rust but was not found",
                    "cargo install cargo-shear",
                )?;
                cargo_shear::lint_files(rs_files, extra_shear_roots)
            };
            (run(), t.elapsed())
        });
        Self { clippy, shear }
    }

    /// Wait for both backends.
    fn join(self) -> (PhaseOut, PhaseOut) {
        let clippy = self
            .clippy
            .map_or_else(|| (Ok(Vec::new()), Duration::ZERO), join_backend);
        (clippy, join_backend(self.shear))
    }
}

/// Wait for a backend thread, re-raising its panic.
fn join_backend<T>(handle: std::thread::ScopedJoinHandle<'_, T>) -> T {
    handle
        .join()
        .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

/// oxlint's output, busy time and type-aware backend.
struct OxlintRun<T> {
    output: T,
    elapsed: Duration,
    backend: Option<oxlint::TypeAwareBackend>,
}

/// oxlint and the typescript-go sidecar, each on its own thread.
struct TsBackends<'scope> {
    ts_files: &'scope [&'scope SourceFile],
    config: &'scope Config,
    oxlint: std::thread::ScopedJoinHandle<'scope, Result<OxlintRun<oxlint::Projectless>>>,
    sidecar: Option<std::thread::ScopedJoinHandle<'scope, PhaseOut>>,
}

impl<'scope> TsBackends<'scope> {
    /// Start the project-free oxlint groups and the sidecar.
    /// `ts_reference` is the project's TS files a partial scan compares against.
    /// A missing oxlint refuses the run: it would under-report.
    /// OS threads: a blocked rayon worker slows the prepass.
    fn spawn(
        scope: &'scope std::thread::Scope<'scope, '_>,
        ts_files: &'scope [&'scope SourceFile],
        ts_reference: &'scope [&'scope SourceFile],
        project_root: std::path::PathBuf,
        config: &'scope Config,
        is_type_aware: bool,
    ) -> Self {
        let oxlint = scope.spawn(move || {
            let path_env = std::env::var_os("PATH");
            oxlint::check(path_env.as_deref())?;
            let backend = is_type_aware
                .then(|| oxlint::resolve_backend(&project_root, path_env.as_deref()))
                .transpose()?;
            if let Some(notice) = backend
                .as_ref()
                .and_then(oxlint::TypeAwareBackend::fallback_notice)
            {
                eprintln!("comply: {notice}");
            }
            let t = Instant::now();
            let output = oxlint::lint_files_projectless(ts_files, config, backend.as_ref())?;
            Ok(OxlintRun {
                output,
                elapsed: t.elapsed(),
                backend,
            })
        });
        // Only rules needing resolved types drive the typescript-go sidecar.
        let sidecar = is_type_aware.then(|| {
            scope.spawn(move || {
                let t = Instant::now();
                (
                    typeaware::lint_files(ts_files, ts_reference, config),
                    t.elapsed(),
                )
            })
        });
        Self {
            ts_files,
            config,
            oxlint,
            sidecar,
        }
    }

    /// Finish oxlint on its own thread once the project loads.
    fn with_project(
        self,
        scope: &'scope std::thread::Scope<'scope, '_>,
        project: &std::sync::Arc<crate::project::ProjectCtx>,
    ) -> TsTail<'scope> {
        let Self {
            ts_files,
            config,
            oxlint,
            sidecar,
        } = self;
        let project = std::sync::Arc::clone(project);
        let oxlint = scope.spawn(move || {
            let run = join_backend(oxlint)?;
            let t = Instant::now();
            let output = oxlint::finish_with_project(ts_files, config, &project, run.output)?;
            Ok(OxlintRun {
                output,
                elapsed: run.elapsed.saturating_add(t.elapsed()),
                backend: run.backend,
            })
        });
        TsTail { oxlint, sidecar }
    }
}

/// [`TsBackends`] finishing against the loaded project.
struct TsTail<'scope> {
    oxlint: std::thread::ScopedJoinHandle<'scope, Result<OxlintRun<Vec<Diagnostic>>>>,
    sidecar: Option<std::thread::ScopedJoinHandle<'scope, PhaseOut>>,
}

impl TsTail<'_> {
    /// Wait for oxlint and the sidecar.
    fn join(self) -> (Result<OxlintRun<Vec<Diagnostic>>>, PhaseOut) {
        let oxlint = join_backend(self.oxlint);
        let sidecar = self
            .sidecar
            .map_or_else(|| (Ok(Vec::new()), Duration::ZERO), join_backend);
        (oxlint, sidecar)
    }
}

/// Files grouped by language family for dispatch.
#[derive(Debug)]
struct FilesByLanguage<'a> {
    ts: Vec<&'a SourceFile>,
    rs: Vec<&'a SourceFile>,
    vue: Vec<&'a SourceFile>,
    json: Vec<&'a SourceFile>,
    toml: Vec<&'a SourceFile>,
    css: Vec<&'a SourceFile>,
    yaml: Vec<&'a SourceFile>,
    dockerfile: Vec<&'a SourceFile>,
    sql: Vec<&'a SourceFile>,
    nginx: Vec<&'a SourceFile>,
}

fn partition_by_language(discovered: &[SourceFile]) -> FilesByLanguage<'_> {
    let of_language = |lang: Language| -> Vec<&SourceFile> {
        discovered.iter().filter(|f| f.language == lang).collect()
    };
    FilesByLanguage {
        ts: discovered
            .iter()
            .filter(|f| f.language.is_typescript_family())
            .collect(),
        rs: of_language(Language::Rust),
        vue: of_language(Language::Vue),
        json: of_language(Language::Json),
        toml: of_language(Language::Toml),
        css: of_language(Language::Css),
        yaml: of_language(Language::Yaml),
        dockerfile: of_language(Language::Dockerfile),
        sql: of_language(Language::Sql),
        nginx: of_language(Language::Nginx),
    }
}

/// Print diagnostics and a summary line.
///
/// On an interactive terminal we render the miette-powered pretty frames so
/// humans get code context and remediation inline. Piped or redirected
/// stdout (CI, grep, editors parsing output) keeps the ESLint-like form so
/// existing pipelines continue to work untouched.
fn report_diagnostics(diagnostics: &[Diagnostic]) {
    if diagnostics.is_empty() {
        println!("comply: all clear");
        return;
    }
    let formatted = if std::io::stdout().is_terminal() {
        output::render_pretty(diagnostics)
    } else {
        output::format_eslint(diagnostics)
    };
    print!("{formatted}");
    eprintln!(
        "\ncomply: {} violation{} found",
        diagnostics.len(),
        if diagnostics.len() == 1 { "" } else { "s" }
    );
}

/// Print diagnostics as a JSON array — nothing else on stdout so editors
/// and CI tools can pipe the output directly into a parser.
fn report_diagnostics_json(diagnostics: &[Diagnostic]) -> Result<()> {
    let json = output::format_json(diagnostics)?;
    println!("{json}");
    Ok(())
}
