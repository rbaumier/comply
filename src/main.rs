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
mod config_files;
mod diagnostic;
mod engine;
mod explain;
mod files;
mod fix;
mod frameworks;
mod function_duplicate_detection;
mod hidden_rust;
mod icu;
mod ignore_comments;
mod index_view;
mod list;
mod lsp;
mod output;
mod oxc_helpers;
mod oxlint;
mod oxlint_config;
mod parsing;
mod process_group;
mod project;
mod rules;
mod runner_helpers;
mod staged_policy;
mod telemetry;
mod toolchain;
mod tui;
mod typeaware;

use rustc_hash::{FxHashMap, FxHashSet};
use std::io::IsTerminal;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;
use cli::{Cli, Command, ConfigAction, ScanMode};
use clippy::canonicalize_or_self as canonical;
use config::Config;
use diagnostic::Diagnostic;
use files::{Language, SourceFile};

/// The whole pipeline is allocation-heavy and massively parallel (one
/// arena + AST + diagnostic buffers per file across every rayon worker).
/// mimalloc's per-thread heaps cut cross-thread allocator contention that
/// the system allocator serializes on, with no behavioural change.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const RAYON_WORKER_STACK_SIZE_BYTES: usize = 32 * 1024 * 1024;

fn main() -> ExitCode {
    rayon::ThreadPoolBuilder::new()
        .stack_size(RAYON_WORKER_STACK_SIZE_BYTES)
        .build_global()
        .ok();
    match run() {
        Ok(true) => ExitCode::from(1),  // violations found
        Ok(false) => ExitCode::from(0), // clean
        Err(e) => {
            eprintln!("{}", output::lines(&failure_message(&e)));
            ExitCode::from(2)
        }
    }
}

/// The stderr text for a failed run.
///
/// Each gap comply diagnosed on purpose gets its remedy.
/// An I/O error may carry one.
/// Anything else asks for a bug report.
fn failure_message(e: &anyhow::Error) -> String {
    let gap = e.chain().find_map(|cause| {
        let carried = cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
            .and_then(|inner| inner.downcast_ref::<toolchain::ToolchainError>());
        cause
            .downcast_ref::<toolchain::ToolchainError>()
            .or(carried)
    });
    match gap {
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

    // A directory named `package.json` roots no package.
    #[test]
    fn package_root_skips_a_directory_named_package_json() {
        let dir = tempfile::TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        crate::files::git_init(&repo);
        std::fs::write(repo.join("package.json"), "{}\n").unwrap();
        let src = repo.join("src");
        std::fs::create_dir_all(src.join("package.json")).unwrap();
        assert_eq!(package_root(&src), repo);
    }

    fn write_ts(dir: &tempfile::TempDir, name: &str, content: &str) -> SourceFile {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        SourceFile {
            path,
            language: Language::TypeScript,
        }
    }

    /// `count` packages in `dir`, each with one changed TypeScript file.
    fn changed_packages(dir: &tempfile::TempDir, count: usize) -> Vec<SourceFile> {
        (0..count)
            .map(|index| {
                let package = dir.path().join(format!("pkg-{index}"));
                std::fs::create_dir_all(&package).unwrap();
                std::fs::write(package.join("package.json"), "{}\n").unwrap();
                let path = package.join("a.ts");
                std::fs::write(&path, "export const A = 1;\n").unwrap();
                SourceFile {
                    path,
                    language: Language::TypeScript,
                }
            })
            .collect()
    }

    #[test]
    fn the_index_covers_every_root_up_to_the_bound() {
        for count in [PACKAGE_ROOTS.saturating_sub(1), PACKAGE_ROOTS] {
            let dir = tempfile::TempDir::new().unwrap();
            let files = changed_packages(&dir, count);
            for package in 0..count {
                let unchanged = dir.path().join(format!("pkg-{package}/b.ts"));
                std::fs::write(unchanged, "export const B = 1;\n").unwrap();
            }
            let indexed = index_files(&files, places_root, dir.path(), None).unwrap();
            let unchanged = indexed
                .iter()
                .filter(|file| file.path.ends_with("b.ts"))
                .count();
            assert_eq!(unchanged, count);
        }
    }

    #[test]
    fn the_index_past_the_bound_names_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let over = PACKAGE_ROOTS.saturating_add(1);
        let files = changed_packages(&dir, over);
        let Err(error) = index_files(&files, places_root, dir.path(), None) else {
            panic!("{over} package roots were indexed");
        };
        let bound = format!("at most {PACKAGE_ROOTS}");
        assert!(error.to_string().contains(&bound), "{error}");
    }

    #[test]
    fn manifests_past_the_bound_walk_no_root() {
        let dir = tempfile::TempDir::new().unwrap();
        let files: Vec<SourceFile> = changed_packages(&dir, PACKAGE_ROOTS.saturating_add(1))
            .into_iter()
            .map(|file| SourceFile {
                path: file.path.with_file_name("package.json"),
                language: Language::Json,
            })
            .collect();
        let indexed = index_files(&files, places_root, dir.path(), None).unwrap();
        assert_eq!(indexed.len(), files.len());
        assert!(
            indexed
                .iter()
                .all(|file| file.path.ends_with("package.json"))
        );
    }

    #[test]
    fn nested_roots_index_a_file_once() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let mut files = changed_packages(&dir, 1);
        let top = dir.path().join("top.css");
        std::fs::write(&top, ".a { margin: 0; }\n").unwrap();
        files.push(SourceFile {
            path: top,
            language: Language::Css,
        });
        let indexed = index_files(&files, places_root, dir.path(), None).unwrap();
        let nested = indexed
            .iter()
            .filter(|file| file.path.ends_with("pkg-0/a.ts"))
            .count();
        assert_eq!(nested, 1);
    }

    // The walk skips `vendor/`. A change there is judged with it.
    #[test]
    fn the_index_walks_the_pruned_directory_of_a_changed_file() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("package.json"), "{}\n").unwrap();
        std::fs::create_dir_all(dir.path().join("vendor/lib")).unwrap();
        let changed = write_ts(&dir, "vendor/lib/a.ts", "export const A = 1;\n");
        write_ts(&dir, "vendor/lib/b.ts", "export const B = 1;\n");
        let indexed = index_files(&[changed], places_root, dir.path(), None).unwrap();
        let sibling = indexed
            .iter()
            .filter(|file| file.path.ends_with("lib/b.ts"));
        assert_eq!(sibling.count(), 1, "{indexed:?}");
    }

    /// `count` hidden directories, each with one changed file.
    fn changed_hidden_dirs(dir: &tempfile::TempDir, count: usize) -> Vec<SourceFile> {
        std::fs::write(dir.path().join("package.json"), "{}\n").unwrap();
        (0..count)
            .map(|index| {
                std::fs::create_dir_all(dir.path().join(format!(".d{index}"))).unwrap();
                write_ts(dir, &format!(".d{index}/a.ts"), "export const A = 1;\n")
            })
            .collect()
    }

    #[test]
    fn pruned_directories_past_the_bound_name_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let files = changed_hidden_dirs(&dir, PACKAGE_ROOTS);
        assert!(index_files(&files, places_root, dir.path(), None).is_ok());
        let dir = tempfile::TempDir::new().unwrap();
        let over = PACKAGE_ROOTS.saturating_add(1);
        let files = changed_hidden_dirs(&dir, over);
        let Err(error) = index_files(&files, places_root, dir.path(), None) else {
            panic!("{over} pruned directories were walked");
        };
        let bound = format!("at most {PACKAGE_ROOTS}");
        assert!(error.to_string().contains(&bound), "{error}");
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

    fn typescript_go_api_missing() -> anyhow::Error {
        toolchain::ToolchainError::Missing {
            what: "type-aware analysis needs the typescript-go API, but \
                   none of typescript >= 7, @typescript/native or \
                   @typescript/native-preview could be resolved from the project"
                .to_owned(),
            install_cmd: "npm install --save-dev typescript@^7".to_owned(),
        }
        .into()
    }

    /// A mandatory toolchain comply asked for and did not get is not a crash:
    /// the user gets the install command, not a bug-report banner.
    #[test]
    fn a_toolchain_gap_reports_the_install_command() {
        let msg = failure_message(&typescript_go_api_missing());
        assert_eq!(
            msg,
            "comply: type-aware analysis needs the typescript-go API, but \
             none of typescript >= 7, @typescript/native or \
             @typescript/native-preview could be resolved from the project.\n\
             Install it with: npm install --save-dev typescript@^7"
        );
        assert!(!msg.contains("crashed unexpectedly"), "{msg}");
        assert!(!msg.contains("github.com/rbaumier/comply/issues"), "{msg}");
    }

    /// The gap is recognised through whatever context the pipeline added on the
    /// way up, so a future `.context(..)` cannot silently restore the banner.
    #[test]
    fn a_toolchain_gap_is_recognised_under_added_context() {
        use anyhow::Context;
        let wrapped = Err::<(), _>(typescript_go_api_missing())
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
#[derive(Default, Debug)]
struct Timings {
    discovery: Duration,
    config: Duration,
    fix: Duration,
    oxlint: Duration,
    engine_ts: Duration,
    type_aware: Duration,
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
    eprintln!("  -- typescript --");
    eprintln!("  oxlint        {}", fmt_ms(t.oxlint));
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
            out.extend(clone_detection::lint_files(files, config));
        }
        if wants(comment_duplicate_detection::RULE_ID) {
            out.extend(comment_duplicate_detection::lint_files(files, &[], config));
        }
        if wants(function_duplicate_detection::RULE_ID) {
            out.extend(function_duplicate_detection::lint_files(files, &[], config));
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
    let mode = cli::ScanMode::All(path);
    let (discovered, divergence) = files::discover(&mode)?;
    hidden_rust::refuse(&mode, &discovered)?;
    if discovered.is_empty() {
        if should_emit_json {
            println!("[]");
        } else {
            println!("comply: no files to lint");
        }
        return Ok(false);
    }

    let groups = config_groups(&mode, discovered)?;
    let is_full_pipeline = filter.iter().any(|id| rule_requires_subprocess(id));
    let type_aware = filter.iter().any(|id| rule_requires_type_aware(id));
    let mut after_suppressions = Vec::new();
    let mut unanalyzed = Vec::new();
    for (config, files) in &groups {
        let (mut diagnostics, project) = if is_full_pipeline {
            let mut timings = Timings::default();
            let divergence = divergence.as_ref();
            collect_all_diagnostics(files, divergence, config, &mut timings, type_aware, false)?
        } else {
            let all_refs: Vec<&SourceFile> = files.iter().collect();
            let project = std::sync::Arc::new(crate::project::ProjectCtx::load(&all_refs, config));
            let mut diags =
                engine::lint_files_with_project(&all_refs, config, &project, Some(filter))?;
            diags.extend(run_cross_file_rules(filter, &all_refs, config));
            report_unlinted(&project);
            (diags, project)
        };
        name_as_discovered(&mut diagnostics, files);
        unanalyzed.extend(project.unanalyzed_snapshot());

        // The full pipeline emits every rule; keep the requested ones.
        let requested: Vec<Diagnostic> = diagnostics
            .into_iter()
            .filter(|d| filter.iter().any(|id| id.as_str() == d.rule_id.as_ref()))
            .collect();

        let after_overrides = apply_config_filters(requested, config);
        let clean_files = project.clean_files_snapshot();
        after_suppressions.extend(ignore_comments::apply_to_all(
            after_overrides,
            files,
            &clean_files,
        ));
    }
    let has_violations = !after_suppressions.is_empty();

    if should_emit_json {
        report_diagnostics_json(after_suppressions, &unanalyzed)?;
    } else {
        report_diagnostics(&after_suppressions, &unanalyzed);
    }
    toolchain::refuse_unanalyzed(&unanalyzed)?;
    Ok(has_violations)
}

/// Top-level lint orchestrator. Returns `true` if any violation was reported.
fn lint_project(cli: &Cli) -> Result<bool> {
    let mut timings = Timings::default();
    let t_total = Instant::now();

    let mode = files::resolve_revisions(cli.scan_mode())?;
    // A staged run judges the index; fixers edit the disk.
    if cli.fix && matches!(mode, ScanMode::Staged) {
        let what = "--fix edits the working tree, but --staged judges the index, so comply \
                    judged nothing. Run `comply --fix` alone, stage what it changed, then run \
                    `comply --staged`"
            .to_owned();
        return Err(toolchain::ToolchainError::Unusable { what }.into());
    }
    let t_discovery = Instant::now();
    let (discovered, divergence) = files::discover(&mode)?;
    hidden_rust::refuse(&mode, &discovered)?;
    timings.discovery = t_discovery.elapsed();
    let changed = cli
        .diff_only
        .then(|| changed_lines::changed_lines(&mode))
        .transpose()?;
    // A deleted manifest may break one the change keeps.
    let is_deleting = changed
        .as_ref()
        .is_some_and(|changed| !changed.deleted().is_empty());

    if discovered.is_empty() && !is_deleting {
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

    // Each file's `comply.toml` is the nearest one above it.
    // So `comply some/path/x.ts` reads `some/path/comply.toml`.
    // No `cd` into the project is needed.
    let t_config = Instant::now();
    let groups = config_groups(&mode, discovered)?;
    timings.config = t_config.elapsed();
    for (config, _) in &groups {
        files::refuse_unindexed(divergence.as_ref(), &config.generated_dirs())?;
    }

    // --fix runs the upstream fixers (oxlint --fix, cargo clippy
    // --fix) over the discovered files BEFORE the lint pass. After
    // the editors finish, comply re-reads the files via the normal
    // pipeline so the user sees what's left — typically the
    // architectural diagnostics no fixer can address.
    if cli.fix {
        let t_fix = Instant::now();
        let mut runs = 0_usize;
        for (config, files) in &groups {
            runs = runs.saturating_add(fix::apply_fixes(files, config, divergence.as_ref())?);
        }
        timings.fix = t_fix.elapsed();
        eprintln!("comply: ran {runs} fixer(s); re-linting");
    }

    let mut after_suppressions = Vec::new();
    let mut unanalyzed = Vec::new();
    for (config, files) in &groups {
        let (mut diagnostics, project) = collect_all_diagnostics(
            files,
            divergence.as_ref(),
            config,
            &mut timings,
            type_aware_rules_active(files, config),
            cli.is_partial_scan(),
        )?;
        name_as_discovered(&mut diagnostics, files);
        unanalyzed.extend(project.unanalyzed_snapshot());
        let after_overrides = apply_config_filters(diagnostics, config);
        let clean_files = project.clean_files_snapshot();
        after_suppressions.extend(ignore_comments::apply_to_all(
            after_overrides,
            files,
            &clean_files,
        ));
    }
    // Code the run executed must not change what it judged.
    files::recheck(divergence.as_ref(), std::iter::empty())?;
    let discovered: Vec<&SourceFile> = groups.iter().flat_map(|(_, files)| files).collect();

    let t_post = Instant::now();
    // Paths stay as discovered unless `--diff-only` makes them repo-relative.
    let mut paths_root = std::path::PathBuf::new();
    if let Some(changed) = &changed {
        paths_root = changed_lines::git_repo_root().unwrap_or(paths_root);
        // comply names discovered paths from the working directory.
        let base = std::env::current_dir().unwrap_or_default();
        let scope: Vec<std::path::PathBuf> = discovered
            .iter()
            .map(|file| changed_lines::normalise_path(&file.path, &paths_root, &base))
            .collect();
        changed_lines::refuse_unread(&mode, &scope, changed)?;
        for diag in &mut after_suppressions {
            let normalised = changed_lines::normalise_path(diag.path.as_ref(), &paths_root, &base);
            diag.path = std::sync::Arc::from(normalised);
        }
        let measured = changed_lines::take_measured(&mut after_suppressions);
        changed_lines::retain_in_diff(&mut after_suppressions, changed);
        // A diff mode judges every file with one config.
        if let Some((config, _)) = groups.first() {
            let made =
                changed_lines::judge_measured(&mode, &paths_root, changed, measured, config)?;
            after_suppressions.extend(made);
            let diff = Diff {
                mode: &mode,
                changed,
                top: &paths_root,
                cwd: &base,
            };
            let (made, notes) =
                judge_kept_manifests(&diff, &discovered, config, divergence.as_ref())?;
            unanalyzed.extend(notes);
            after_suppressions.extend(made);
        }
    }
    if cli.fix {
        let rewritten = fix::rewrite_copy(&mut after_suppressions, &paths_root);
        eprintln!("comply: rewrote {rewritten} copy finding(s)");
    }
    timings.post = t_post.elapsed();

    // A rule that read nothing would print a false verdict.
    crate::index_view::refuse_unreadable()?;
    crate::files::refuse_root_check_failure()?;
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
            let theme = groups.first().and_then(|(config, _)| config.theme());
            tui::run(after_suppressions, sources, display_root, theme)?;
        } else {
            report_diagnostics(&after_suppressions, &unanalyzed);
        }
    } else if cli.should_emit_json {
        report_diagnostics_json(after_suppressions, &unanalyzed)?;
    } else {
        report_diagnostics(&after_suppressions, &unanalyzed);
    }
    if cli.timings {
        print_timings(&timings);
    }
    toolchain::refuse_unanalyzed(&unanalyzed)?;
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

/// The discovered files, grouped by the `comply.toml` above them.
/// A path scan judges each group with its own.
/// A git scope keeps one group and refuses foreign files.
fn config_groups(
    mode: &ScanMode,
    discovered: Vec<SourceFile>,
) -> Result<Vec<(Config, Vec<SourceFile>)>> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let anchor = |file: &SourceFile| {
        file.path
            .parent()
            .map_or_else(|| cwd.clone(), std::path::Path::to_path_buf)
    };
    if !matches!(mode, ScanMode::All(_)) {
        // A file under the working directory picks the config first.
        let is_below = |file: &&SourceFile| {
            let is_above = file.path.starts_with("..") || file.path.is_absolute();
            !is_above
        };
        let first = discovered
            .iter()
            .find(is_below)
            .or(discovered.first())
            .map_or_else(|| cwd.clone(), anchor);
        let config = Config::load_from(&first)?;
        files::refuse_foreign_configs(mode, &discovered, config.dir())?;
        return Ok(vec![(config, discovered)]);
    }
    let mut governing: FxHashMap<std::path::PathBuf, Option<std::path::PathBuf>> =
        FxHashMap::default();
    let mut groups: Vec<(Option<std::path::PathBuf>, Config, Vec<SourceFile>)> = Vec::new();
    for file in discovered {
        let dir = anchor(&file);
        let home = governing
            .entry(dir.clone())
            .or_insert_with(|| config::find_comply_toml(&dir).map(|path| canonical(&path)))
            .clone();
        match groups.iter_mut().find(|(seen, _, _)| *seen == home) {
            Some((_, _, files)) => files.push(file),
            None => groups.push((home, Config::load_from(&dir)?, vec![file])),
        }
    }
    let groups = groups.into_iter().map(|(_, config, files)| (config, files));
    Ok(groups.collect())
}

/// Names each finding's file as the scan found it.
/// Tools such as clippy name it in full instead.
fn name_as_discovered(diagnostics: &mut [Diagnostic], files: &[SourceFile]) {
    let shown: FxHashSet<&std::path::Path> = files.iter().map(|f| f.path.as_path()).collect();
    let is_renamed = |diag: &&mut Diagnostic| !shown.contains(diag.path.as_ref());
    let mut renamed = diagnostics.iter_mut().filter(is_renamed).peekable();
    if renamed.peek().is_none() {
        return;
    }
    let found: FxHashMap<std::path::PathBuf, &std::path::Path> = files
        .iter()
        .map(|file| (canonical(&file.path), file.path.as_path()))
        .collect();
    for diag in renamed {
        if let Some(path) = found.get(&canonical(&diag.path)) {
            diag.path = std::sync::Arc::from(*path);
        }
    }
}

/// The directory a walk up from `file` starts in.
fn walk_start<'a>(file: &'a std::path::Path, cwd: &'a std::path::Path) -> &'a std::path::Path {
    let parent = file.parent().unwrap_or(std::path::Path::new("."));
    if parent.as_os_str().is_empty() {
        cwd
    } else {
        parent
    }
}

/// The package above `start`: its nearest `package.json`, else `.git`.
fn package_root(start: &std::path::Path) -> std::path::PathBuf {
    let root = crate::project::walk_up_finding(start, "package.json")
        .or_else(|| crate::project::walk_up_finding(start, ".git"))
        .unwrap_or_else(|| start.to_path_buf());
    if root.as_os_str().is_empty() {
        std::path::PathBuf::from(".")
    } else {
        root
    }
}

/// The most package roots one partial scan covers.
/// Each costs a walk of its whole package.
const PACKAGE_ROOTS: usize = 16;

/// A package root, and the path it was found as.
struct PackageRoot<'a> {
    found_as: std::path::PathBuf,
    files: Vec<&'a SourceFile>,
}

/// Whether cross-file rules judge `file`, so its root is walked.
/// A JSON file counts when it holds Kubernetes objects.
fn places_root(file: &SourceFile) -> bool {
    if file.language.is_judged_across_files() {
        return true;
    }
    let is_json = file.language == Language::Json;
    is_json
        && crate::index_view::read(&file.path).is_ok_and(|bytes| {
            let facts = crate::project::k8s_index::FileExtract::of(&file.path, &bytes);
            facts != crate::project::k8s_index::FileExtract::default()
        })
}

/// The package roots of `files`, keyed by canonical path.
/// Past [`PACKAGE_ROOTS`] roots, the scan is refused.
/// An uncovered root would pass unjudged.
fn package_roots<'a>(
    files: &[&'a SourceFile],
    cwd: &std::path::Path,
) -> Result<std::collections::BTreeMap<std::path::PathBuf, PackageRoot<'a>>> {
    let mut roots: std::collections::BTreeMap<std::path::PathBuf, PackageRoot<'a>> =
        std::collections::BTreeMap::new();
    for file in files {
        let found_as = package_root(walk_start(&file.path, cwd));
        roots
            .entry(canonical(&found_as))
            .or_insert_with(|| PackageRoot {
                found_as,
                files: Vec::new(),
            })
            .files
            .push(file);
    }
    if roots.len() > PACKAGE_ROOTS {
        let what = format!(
            "this change spans {} package roots, and a partial scan covers at most \
             {PACKAGE_ROOTS}. Commit the packages in smaller sets, or scan the tree with \
             `comply .`",
            roots.len()
        );
        return Err(crate::toolchain::ToolchainError::Unusable { what }.into());
    }
    Ok(roots)
}

/// The files of each `changed` file's package root.
/// Cross-file rules judge a change against its own package.
/// Only a file they judge has its root walked.
/// `places_root` says which files they judge.
fn index_files(
    changed: &[SourceFile],
    places_root: impl Fn(&SourceFile) -> bool,
    cwd: &std::path::Path,
    divergence: Option<&files::Divergence>,
) -> Result<Vec<SourceFile>> {
    let judged: Vec<&SourceFile> = changed.iter().filter(|file| places_root(file)).collect();
    let mut seen: FxHashSet<std::path::PathBuf> = FxHashSet::default();
    let mut indexed = Vec::new();
    let mut pruned = std::collections::BTreeSet::new();
    for root in package_roots(&judged, cwd)?.into_values() {
        let top = canonical(&root.found_as);
        let ancestors = root
            .files
            .iter()
            .filter_map(|file| files::pruned_ancestor(&top, &canonical(&file.path)));
        pruned.extend(ancestors);
        // Nested roots overlap; a file joins once.
        let walked = files::walk(&root.found_as, divergence)?;
        indexed.extend(
            walked
                .into_iter()
                .filter(|file| seen.insert(canonical(&file.path))),
        );
    }
    // Index the pruned directory of each changed file.
    if pruned.len() > PACKAGE_ROOTS {
        let what = format!(
            "this change spans {} directories the walk skips, and a partial scan \
             covers at most {PACKAGE_ROOTS}. Commit them in smaller sets",
            pruned.len()
        );
        return Err(crate::toolchain::ToolchainError::Unusable { what }.into());
    }
    for dir in pruned {
        let walked = files::walk(&dir, divergence)?;
        indexed.extend(
            walked
                .into_iter()
                .filter(|file| seen.insert(canonical(&file.path))),
        );
    }
    // The other changed files still place the project root.
    let others = changed
        .iter()
        .filter(|file| seen.insert(canonical(&file.path)))
        .map(|file| SourceFile {
            path: file.path.clone(),
            language: file.language,
        });
    indexed.extend(others);
    // Walks yield `./src/…` or absolute paths; changed files are `src/…`.
    // Rules compare paths by name, so all take one form.
    let named = indexed.into_iter().map(|file| SourceFile {
        path: files::named_from(cwd, &file.path),
        language: file.language,
    });
    Ok(named.collect())
}

/// Apply every linter (oxlint + custom rules) and collect diagnostics.
/// The project also returned holds the run's notes.
fn collect_all_diagnostics(
    discovered: &[SourceFile],
    divergence: Option<&files::Divergence>,
    config: &Config,
    timings: &mut Timings,
    type_aware: bool,
    is_partial: bool,
) -> Result<(Vec<Diagnostic>, std::sync::Arc<crate::project::ProjectCtx>)> {
    let by_lang = partition_by_language(discovered);
    let mut diagnostics = Vec::with_capacity(discovered.len());

    // In diff modes the discovered set only contains changed files.
    // Cross-file rules (unused-dependency, dead-export, unused-file) need
    // a complete import index, so walk the full project tree for the
    // ProjectCtx when running a partial scan.
    let full_project_files: Vec<SourceFile>;
    let cwd = std::env::current_dir().unwrap_or_default();
    let index_refs: Vec<&SourceFile> = if is_partial {
        full_project_files = index_files(discovered, places_root, &cwd, divergence)?;
        full_project_files.iter().collect()
    } else {
        full_project_files = Vec::new();
        discovered.iter().collect()
    };
    let linted: Vec<std::path::PathBuf> = if is_partial {
        discovered
            .iter()
            .filter_map(|f| std::fs::canonicalize(&f.path).ok())
            .collect()
    } else {
        Vec::new()
    };
    // Unscanned project files: cross-file rules compare scanned code against them.
    let linted_set: FxHashSet<&std::path::Path> = linted.iter().map(|p| p.as_path()).collect();
    let reference: Vec<&SourceFile> = full_project_files
        .iter()
        .filter(|f| {
            std::fs::canonicalize(&f.path).map_or(true, |p| !linted_set.contains(p.as_path()))
        })
        .collect();

    let clones_enabled =
        index_refs.len() >= 2 && !config.is_rule_globally_disabled(clone_detection::RULE_ID);
    let dup_comments_enabled = index_refs.len() >= 2
        && !config.is_rule_globally_disabled(comment_duplicate_detection::RULE_ID);
    let func_dups_enabled = index_refs.len() >= 2
        && !config.is_rule_globally_disabled(function_duplicate_detection::RULE_ID);

    // Clone detection only needs the file list, not the import index, so its
    // `rayon::join` arm runs concurrently with the other arm's full chain:
    // `ProjectCtx::load` (index build) followed by the language engines.
    // Building the index is no longer a serial prelude — it overlaps the
    // clones' tree-sitter tokenize pass, and the engine overlaps the clones'
    // sequential tail as before. The engine arm owns the project and returns
    // it so it escapes for the post-filtering passes below.
    let engine_work =
        || -> Result<(std::sync::Arc<crate::project::ProjectCtx>, Vec<Diagnostic>)> {
            let project =
                std::sync::Arc::new(crate::project::ProjectCtx::load(&index_refs, config));

            if is_partial {
                project.set_linted_paths(linted.clone());
            }

            let mut diags = Vec::with_capacity(discovered.len());
            if !by_lang.ts.is_empty() {
                diags.extend(lint_typescript(
                    &by_lang.ts,
                    config,
                    &project,
                    timings,
                    type_aware,
                    is_partial,
                )?);
            }
            if !by_lang.rs.is_empty() {
                diags.extend(lint_rust(
                    &by_lang.rs,
                    divergence,
                    config,
                    &project,
                    timings,
                    is_partial,
                )?);
            }
            if !by_lang.vue.is_empty() {
                let t = Instant::now();
                let vue_diags =
                    engine::lint_files_with_project(&by_lang.vue, config, &project, None)?;
                timings.engine_vue = timings.engine_vue.saturating_add(t.elapsed());
                diags.extend(vue_diags);
            }
            if !by_lang.json.is_empty() {
                diags.extend(engine::lint_files_with_project(
                    &by_lang.json,
                    config,
                    &project,
                    None,
                )?);
            }
            // Text/tree-sitter-only languages share the same engine entry point as
            // vue/json; the engine picks each rule by its declared `Language`. Each
            // bucket stays behind `is_empty()` so a project without these file types
            // pays nothing.
            for bucket in [
                &by_lang.toml,
                &by_lang.css,
                &by_lang.yaml,
                &by_lang.dockerfile,
                &by_lang.sql,
                &by_lang.nginx,
            ] {
                if !bucket.is_empty() {
                    diags.extend(engine::lint_files_with_project(
                        bucket, config, &project, None,
                    )?);
                }
            }
            Ok((project, diags))
        };
    let clones_work = || -> (Vec<Diagnostic>, std::time::Duration) {
        if !clones_enabled {
            return (Vec::new(), std::time::Duration::ZERO);
        }
        let t = Instant::now();
        // The first file seen is canonical, so references go first.
        let all_refs: Vec<&SourceFile> = reference.iter().copied().chain(discovered).collect();
        let d = clone_detection::lint_files(&all_refs, config);
        (d, t.elapsed())
    };
    let dup_comments_work = || -> Vec<Diagnostic> {
        if !dup_comments_enabled {
            return Vec::new();
        }
        let all_refs: Vec<&SourceFile> = discovered.iter().collect();
        comment_duplicate_detection::lint_files(&all_refs, &reference, config)
    };
    let func_dups_work = || -> Vec<Diagnostic> {
        if !func_dups_enabled {
            return Vec::new();
        }
        let all_refs: Vec<&SourceFile> = discovered.iter().collect();
        function_duplicate_detection::lint_files(&all_refs, &reference, config)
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
    // Each `comply.toml` group adds its own time.
    timings.clones = timings.clones.saturating_add(clones_elapsed);

    if project.has_framework("drizzle") {
        diagnostics.retain(|d| {
            !(d.rule_id.as_ref() == "oxc/no-barrel-file"
                && d.path.file_name().is_some_and(|n| n == "schema.ts"))
        });
    }

    diagnostics.retain(|d| !is_exempt_barrel_entry_point(d, &project));

    report_unlinted(&project);
    Ok((diagnostics, project))
}

/// What `--diff-only` reads of the change.
struct Diff<'a> {
    /// The scan mode, which names the base side.
    mode: &'a ScanMode,
    /// The lines and files the change touches.
    changed: &'a changed_lines::ChangedLines,
    /// The repository root.
    top: &'a std::path::Path,
    /// The directory discovered paths start from.
    cwd: &'a std::path::Path,
}

/// Findings from the root, then the files left unanalyzed.
type Judged = (Vec<Diagnostic>, Vec<(std::path::PathBuf, String)>);

/// Linked findings the change makes in files it keeps.
/// Moved index facts alone can make one.
/// A finding the base also gives is old.
fn judge_kept_manifests(
    diff: &Diff,
    discovered: &[&SourceFile],
    config: &Config,
    divergence: Option<&files::Divergence>,
) -> Result<Judged> {
    let linked = diff.changed.linked_rules();
    let moved = if linked.is_empty() {
        Vec::new()
    } else {
        moved_manifests(diff, discovered)?
    };
    if moved.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let rel = |path: &std::path::Path| changed_lines::normalise_path(path, diff.top, diff.cwd);
    let deleted: FxHashSet<&std::path::Path> = diff
        .changed
        .deleted()
        .iter()
        .map(std::path::PathBuf::as_path)
        .collect();
    // Each moved file holds or held objects. It places its root.
    // A deleted file places its root. It holds nothing.
    let mut manifests: Vec<(std::path::PathBuf, SourceFile)> =
        index_files(&moved, |_| true, diff.cwd, divergence)?
            .into_iter()
            .filter(|file| matches!(file.language, Language::Yaml | Language::Json))
            .map(|file| (rel(&file.path), file))
            .filter(|(path, _)| !deleted.contains(path.as_path()))
            .collect();
    // Both indexes read their files in one order.
    manifests.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    let manifest_refs: Vec<&SourceFile> = manifests.iter().map(|(_, file)| file).collect();
    let index = crate::project::k8s_index::K8sIndex::build(&manifest_refs);
    let head = std::sync::Arc::new(crate::project::ProjectCtx::with_k8s_index(index));
    let indexed: FxHashSet<std::path::PathBuf> = manifests
        .iter()
        .map(|(path, _)| path.clone())
        .chain(diff.changed.deleted().iter().cloned())
        .collect();
    let touched: FxHashSet<std::path::PathBuf> = discovered
        .iter()
        .map(|file| rel(&file.path))
        .chain(diff.changed.deleted().iter().cloned())
        .collect();
    let kept: Vec<SourceFile> = manifests
        .into_iter()
        .filter(|(path, _)| !touched.contains(path))
        .map(|(_, file)| file)
        .collect();
    let refs: Vec<&SourceFile> = kept.iter().collect();
    let found = engine::lint_files_with_project(&refs, config, &head, Some(linked.as_slice()))?;
    report_unlinted(&head);
    let found = apply_config_filters(found, config);
    let found = ignore_comments::apply_to_all(found, &kept, &head.clean_files_snapshot());
    let mut notes = head.unanalyzed_snapshot();
    if found.is_empty() {
        return Ok((found, notes));
    }
    // The base side judges the flagged files again.
    let is_indexed = |path: &std::path::Path| {
        let language = Language::from_path(path);
        indexed.contains(path)
            && language.is_some_and(crate::project::k8s_index::is_manifest_language)
    };
    let base = changed_lines::base_files(diff.mode, diff.top, is_indexed)?;
    let index = crate::project::k8s_index::K8sIndex::from_sources(&base);
    let before_ctx = std::sync::Arc::new(crate::project::ProjectCtx::with_k8s_index(index));
    let flagged: FxHashSet<&std::path::Path> =
        found.iter().map(|diag| diag.path.as_ref()).collect();
    let rejudged: Vec<&SourceFile> = kept
        .iter()
        .filter(|file| flagged.contains(file.path.as_path()))
        .collect();
    let before =
        engine::lint_files_with_project(&rejudged, config, &before_ctx, Some(linked.as_slice()))?;
    notes.extend(before_ctx.unanalyzed_snapshot());
    let key = |diag: &Diagnostic| {
        let path = diag.path.clone();
        (diag.rule_id.clone(), path, diag.line, diag.message.clone())
    };
    let known: FxHashSet<_> = before.iter().map(key).collect();
    let made = found
        .into_iter()
        .filter(|diag| !known.contains(&key(diag)))
        .map(|mut diag| {
            diag.path = std::sync::Arc::from(rel(&diag.path));
            diag
        })
        .collect();
    Ok((made, notes))
}

/// The changed manifest files whose index facts move.
/// A deleted file moves the facts it held.
fn moved_manifests(diff: &Diff, discovered: &[&SourceFile]) -> Result<Vec<SourceFile>> {
    use crate::project::k8s_index::FileExtract;
    let rel = |path: &std::path::Path| changed_lines::normalise_path(path, diff.top, diff.cwd);
    let mut facts: FxHashMap<std::path::PathBuf, FileExtract> = FxHashMap::default();
    for file in discovered
        .iter()
        .filter(|file| crate::project::k8s_index::is_manifest_language(file.language))
    {
        let bytes = crate::index_view::read(&file.path)?;
        facts.insert(rel(&file.path), FileExtract::of(&file.path, &bytes));
    }
    for path in diff.changed.deleted() {
        facts.insert(path.clone(), FileExtract::default());
    }
    if facts.is_empty() {
        return Ok(Vec::new());
    }
    let base = changed_lines::base_files(diff.mode, diff.top, |path| facts.contains_key(path))?;
    let before: FxHashMap<std::path::PathBuf, FileExtract> = base
        .iter()
        .map(|(path, bytes)| (path.clone(), FileExtract::of(path, bytes)))
        .collect();
    let empty = FileExtract::default();
    Ok(facts
        .iter()
        .filter(|(path, now)| before.get(*path).unwrap_or(&empty) != *now)
        .filter_map(|(path, _)| {
            let language = Language::from_path(path)?;
            let path = diff.top.join(path);
            Some(SourceFile { path, language })
        })
        .collect())
}

/// Names the files the engine held back, grouped by why.
/// Each group names twenty files at most.
fn report_unlinted(project: &crate::project::ProjectCtx) {
    let snapshot = project.unlinted_snapshot();
    let mut by_why: std::collections::BTreeMap<&str, Vec<&std::path::Path>> =
        std::collections::BTreeMap::new();
    for (path, why) in &snapshot {
        by_why.entry(why).or_default().push(path);
    }
    for (why, paths) in by_why {
        let names = toolchain::named_paths(&paths, toolchain::NAMED_FILES);
        eprintln!("comply: {} file(s) {why}, not linted:{names}", paths.len());
    }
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

/// Lint Rust files via clippy subprocess + custom tree-sitter rules.
/// The two passes are complementary: clippy catches type-aware lints
/// and the standard library footguns; custom rules catch the architecture
/// and naming concerns that clippy doesn't model.
fn lint_rust(
    rs_files: &[&SourceFile],
    divergence: Option<&files::Divergence>,
    config: &Config,
    project: &std::sync::Arc<crate::project::ProjectCtx>,
    timings: &mut Timings,
    is_partial: bool,
) -> Result<Vec<Diagnostic>> {
    // Both passes start cargo, which reads every cargo config.
    // A config hiding findings is refused before either starts.
    // A FIFO include would block cargo forever.
    clippy::refuse_hiding_cargo_configs()?;
    clippy::refuse_hiding_manifests(rs_files)?;
    // clippy and cargo-shear each back Rust rules.
    // A missing one is refused, never a false "clean".
    // Each workspace's toolchain must hold clippy when it runs.
    require_linter(
        cargo_shear::is_available()?,
        "cargo shear is required to lint Rust but was not found",
        "cargo install cargo-shear",
    )?;

    // All three phases below are independent: they read the same input
    // slice but never mutate shared state and each spawns its own
    // subprocess (clippy/shear) or runs a pure in-process AST
    // walk (engine). Running them in parallel is a straightforward win.
    //
    // Caveat: clippy and shear both shell out to `cargo`, which grabs
    // a file-based lock on `target/`. Under contention they partially
    // serialize on that lock — benchmarks still show a meaningful gain
    // because cargo-metadata parsing and I/O overlap between the two.
    //
    // Each closure measures its own wall-clock via `Instant::now()` and
    // returns `(Result<Vec<Diagnostic>>, Duration)` so the main thread
    // can feed phase durations back into `Timings` after the join.
    type PhaseOut = (Result<Vec<Diagnostic>>, Duration);

    let unanalyzed = if is_partial {
        crate::toolchain::Unanalyzed::Refuse
    } else {
        crate::toolchain::Unanalyzed::Note(project)
    };
    let clippy_phase = || -> PhaseOut {
        let t = Instant::now();
        (
            clippy::lint_files(
                rs_files,
                config,
                project.import_index(),
                unanalyzed,
                divergence,
            ),
            t.elapsed(),
        )
    };
    let shear_phase = || -> PhaseOut {
        let t = Instant::now();
        (cargo_shear::lint_files(rs_files, divergence), t.elapsed())
    };
    let project2 = std::sync::Arc::clone(project);
    let engine_phase = || -> PhaseOut {
        let t = Instant::now();
        (
            engine::lint_files_with_project(rs_files, config, &project2, None),
            t.elapsed(),
        )
    };

    // rayon::join(|| join(a, b), c) runs all three closures on rayon's
    // worker pool in parallel when workers are available.
    let ((clippy_out, shear_out), engine_out) =
        rayon::join(|| rayon::join(clippy_phase, shear_phase), engine_phase);

    let mut diagnostics = Vec::new();

    let (clippy_res, clippy_dur) = clippy_out;
    timings.clippy = timings.clippy.saturating_add(clippy_dur);
    diagnostics.extend(clippy_res?);

    let (shear_res, shear_dur) = shear_out;
    timings.cargo_shear = timings.cargo_shear.saturating_add(shear_dur);
    diagnostics.extend(shear_res?);

    let (engine_res, engine_dur) = engine_out;
    timings.engine_rs = timings.engine_rs.saturating_add(engine_dur);
    diagnostics.extend(engine_res?);

    Ok(diagnostics)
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

fn lint_typescript(
    ts_files: &[&SourceFile],
    config: &Config,
    project: &std::sync::Arc<crate::project::ProjectCtx>,
    timings: &mut Timings,
    type_aware: bool,
    is_partial: bool,
) -> Result<Vec<Diagnostic>> {
    // oxlint backs the TS/JS lints, from a build comply pins.
    // Without one for this machine, comply refuses to run.
    // A lockfile naming an unpinned release fails later, in `oxlint`.
    if !oxlint::is_available() {
        return Err(toolchain::ToolchainError::Unusable {
            what: "comply pins no oxlint build for this machine.\n\
                   comply runs on macOS and Linux (glibc), x64 and arm64"
                .to_owned(),
        }
        .into());
    }

    type PhaseOut = (Result<Vec<Diagnostic>>, Duration);

    let unanalyzed = if is_partial {
        crate::toolchain::Unanalyzed::Refuse
    } else {
        crate::toolchain::Unanalyzed::Note(project)
    };
    let project2 = std::sync::Arc::clone(project);
    let oxlint_phase = || -> PhaseOut {
        let t = Instant::now();
        (
            oxlint::lint_files(ts_files, config, project, type_aware, unanalyzed),
            t.elapsed(),
        )
    };
    let engine_phase = || -> PhaseOut {
        let t = Instant::now();
        (
            engine::lint_files_with_project(ts_files, config, &project2, None),
            t.elapsed(),
        )
    };

    let (oxlint_out, engine_out) = rayon::join(oxlint_phase, engine_phase);

    let mut diagnostics = Vec::new();

    let (oxlint_res, oxlint_dur) = oxlint_out;
    timings.oxlint = timings.oxlint.saturating_add(oxlint_dur);
    diagnostics.extend(oxlint_res?);

    let (engine_res, engine_dur) = engine_out;
    timings.engine_ts = timings.engine_ts.saturating_add(engine_dur);
    diagnostics.extend(engine_res?);

    // Type-aware sidecar phase: only when a rule still needs it. Drives a
    // TypeScript checker (typescript-go) through a Node sidecar to run the
    // custom rules that need resolved types.
    if type_aware {
        let t = Instant::now();
        let res = typeaware::lint_files(ts_files, config);
        timings.type_aware = timings.type_aware.saturating_add(t.elapsed());
        diagnostics.extend(res?);
    }

    Ok(diagnostics)
}

/// Print diagnostics and a summary line.
///
/// On an interactive terminal we render the miette-powered pretty frames so
/// humans get code context and remediation inline. Piped or redirected
/// stdout (CI, grep, editors parsing output) keeps the ESLint-like form so
/// existing pipelines continue to work untouched.
fn report_diagnostics(diagnostics: &[Diagnostic], unanalyzed: &[(std::path::PathBuf, String)]) {
    if diagnostics.is_empty() {
        // A run that left a file unanalyzed is never clear.
        if !unanalyzed.is_empty() {
            return;
        }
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
/// Each unanalyzed file adds a `comply-unanalyzed` entry.
fn report_diagnostics_json(
    mut diagnostics: Vec<Diagnostic>,
    unanalyzed: &[(std::path::PathBuf, String)],
) -> Result<()> {
    diagnostics.extend(unanalyzed.iter().map(|(path, why)| Diagnostic {
        path: std::sync::Arc::from(path.as_path()),
        line: 1,
        column: 1,
        rule_id: "comply-unanalyzed".into(),
        message: why.clone(),
        severity: diagnostic::Severity::Error,
        span: None,
    }));
    let json = output::format_json(&diagnostics)?;
    println!("{json}");
    Ok(())
}
