//! Shared path classifiers used by multiple rules.
//!
//! Centralised so `unused-file` and `dead-export` agree on what counts as a
//! config file and don't drift apart over time.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;

use crate::project::ProjectCtx;

thread_local! {
    /// Per-thread memo of `canonicalize`. The project root and each file's
    /// parent directory are canonicalized once per classifier call; the same
    /// directories recur across thousands of files in a run, and the project
    /// root is constant. canonicalize hits the filesystem (one syscall per
    /// path segment), so memoizing collapses the bulk of those syscalls.
    /// Results are deterministic for the duration of a run, so the memo is
    /// output-identical to calling `canonicalize` directly.
    static CANON_CACHE: RefCell<FxHashMap<PathBuf, PathBuf>> =
        RefCell::new(FxHashMap::default());
}

/// `std::fs::canonicalize(p)` with a per-thread memo, falling back to `p`
/// itself on error (same as the previous inline `unwrap_or_else`).
fn canonicalize_cached(p: &Path) -> PathBuf {
    CANON_CACHE.with(|c| {
        if let Some(v) = c.borrow().get(p) {
            return v.clone();
        }
        let v = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        c.borrow_mut().insert(p.to_path_buf(), v.clone());
        v
    })
}

/// True when `candidate` matches at least one glob in `patterns`.
///
/// The caller decides what a pattern is matched against — a file path, an
/// import specifier — because `globset` reads both as a `/`-separated
/// candidate. A malformed pattern matches nothing instead of aborting: a typo
/// in user config silences that one pattern, it never fails the run. An empty
/// list matches nothing, which is what turns a glob-configured rule off.
pub fn matches_any_glob(candidate: impl AsRef<Path>, patterns: &[String]) -> bool {
    let candidate = candidate.as_ref();
    patterns.iter().any(|pattern| {
        globset::Glob::new(pattern)
            .ok()
            .is_some_and(|glob| glob.compile_matcher().is_match(candidate))
    })
}

/// True if `path` is a build/tooling config file. Matches `*.config.*`
/// (e.g. `vite.config.ts`, `jest.config.js`), the Vitest `*.workspace.*`
/// convention (e.g. `vitest.workspace.ts`, loaded by filename and never
/// imported), the Tailwind `*.preset.*` convention (e.g. `ui.preset.ts`,
/// `tailwind.preset.ts`) — a preset is the Tailwind equivalent of
/// `tailwind.config.ts`, a build-time CSS-config artifact loaded by the
/// toolchain and never shipped as runtime code — dotfile-rc entries (e.g.
/// `.eslintrc.js`, `.babelrc.ts`), and the extensionless Knip config name
/// (`knip.ts`/`knip.js`) — the Knip tool reads its config by filename and never
/// `import`s it, so its `default` export has no static importer. `knip.config.*`
/// is already covered by the `*.config.*` branch. A file whose base name is
/// exactly `config.<ext>` is a documentation-framework config entry point only
/// under a docs-source convention location: VitePress auto-discovers the site
/// config (`.vitepress/config.ts`) and per-locale additional configs
/// (`docs/config.ts`, `docs/ja/config.ts`) by filesystem convention, never
/// through a static `import`, so their `default` export has no in-project
/// importer. A top-level `config.<ext>` with no directory prefix is likewise a
/// root config entry point. A bare `config.<ext>` in ordinary source
/// (`src/config.ts`) is app code whose exports are statically imported, so it
/// stays subject to the rule.
pub fn is_config_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if stem.ends_with(".config") || stem.ends_with(".workspace") || stem.ends_with(".preset") {
        return true;
    }
    if name.starts_with('.') && stem.ends_with("rc") {
        return true;
    }
    if matches!(name, "knip.ts" | "knip.js") {
        return true;
    }
    if matches!(
        name,
        "config.ts" | "config.js" | "config.mts" | "config.mjs" | "config.cjs" | "config.cts"
    ) {
        // Only a top-level `config.<ext>` (no directory prefix) or one under a
        // docs-source convention directory (VitePress `docs/`/`.vitepress/`) is
        // a framework-consumed config entry point; a bare `config.ts` nested in
        // application source stays flaggable.
        let has_dir_prefix = path.parent().is_some_and(|p| !p.as_os_str().is_empty());
        let under_docs_convention = path
            .components()
            .any(|c| matches!(c.as_os_str().to_str(), Some("docs") | Some(".vitepress")));
        return !has_dir_prefix || under_docs_convention;
    }
    false
}

/// npm lockfile basenames. Both store the resolved dependency tree under a
/// `packages` map whose root-project entry is keyed by the empty string `""` —
/// a format mandated by the npm CLI for lockfile v2/v3, not an authoring
/// mistake. `package-lock.json` is written by `npm install`; `npm-shrinkwrap.json`
/// is the publishable variant produced by `npm shrinkwrap`.
const NPM_LOCKFILE_NAMES: &[&str] = &["package-lock.json", "npm-shrinkwrap.json"];

/// True when `path` is an npm lockfile (`package-lock.json` or
/// `npm-shrinkwrap.json`). These machine-generated files key the root package
/// under the empty string `""` in their `packages` map by npm's specification,
/// so empty-object-key checks must skip them.
pub fn is_npm_lockfile(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| NPM_LOCKFILE_NAMES.contains(&name))
}

/// True when `path` lives inside a jscodeshift codemod fixture directory: an
/// ancestor directory whose name ends in `.test` (e.g.
/// `menu-item-primary-text.test/actual.js`). These directories hold the
/// pre-/post-transformation snippets a codemod operates on; their JSX
/// references components without importing them on purpose, so identifier-
/// resolution rules must not lint them.
pub fn is_codemod_fixture_file(path: &Path) -> bool {
    path.parent().is_some_and(|parent| {
        parent.components().any(|c| {
            c.as_os_str()
                .to_str()
                .is_some_and(|seg| seg.ends_with(".test"))
        })
    })
}

/// Base file-name stems for Next.js App Router metadata file conventions. The
/// code-generating variant of each (`.ts`/`.tsx`/`.js`/`.jsx`) exports a
/// framework-consumed function (`sitemap()`, `robots()`, `Image()`, …) that
/// Next.js calls directly to produce a route asset (`sitemap.xml`,
/// `robots.txt`, an OG image, a manifest). They are not deduplication-eligible
/// data fetchers shared across a render tree. The image stems
/// (`opengraph-image`/`twitter-image`/`icon`/`apple-icon`) may carry a numeric
/// suffix (e.g. `icon1.tsx`), so the file stem is compared after trailing
/// digits are stripped.
const NEXT_METADATA_CONVENTION_STEMS: &[&str] = &[
    "sitemap",
    "robots",
    "manifest",
    "opengraph-image",
    "twitter-image",
    "icon",
    "apple-icon",
    "favicon",
];

/// True when `path` is a Next.js App Router metadata file convention in its
/// code-generating form: a file whose basename stem (after stripping a trailing
/// numeric suffix) is one of [`NEXT_METADATA_CONVENTION_STEMS`] and whose
/// extension is a JS/TS module (`.ts`/`.tsx`/`.js`/`.jsx`). The framework
/// invokes the file's exports directly to generate a route asset, so an async
/// export here is a lifecycle endpoint, not a cacheable fetcher.
pub fn is_next_metadata_convention_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let mut parts = name.rsplitn(2, '.');
    let ext = parts.next().unwrap_or("");
    let Some(stem) = parts.next() else {
        return false;
    };
    if !matches!(ext, "ts" | "tsx" | "js" | "jsx") {
        return false;
    }
    let stem = stem.trim_end_matches(|c: char| c.is_ascii_digit());
    NEXT_METADATA_CONVENTION_STEMS.contains(&stem)
}

/// True when `path` is a linter/parser test-spec fixture: a file under a
/// `tests/specs/` directory (a `specs` segment directly inside a `tests`/`tests-*`
/// segment) whose basename stem is `valid`/`invalid` (e.g. `invalid.jsx`,
/// `valid.ts`), or any `.snap`/`.snap.<ext>` snapshot file under that same
/// directory. This is the convention used by Rust-based JS linters/parsers
/// (rome-tools, Biome): `invalid.*` files hold code the linter-under-test should
/// flag, `valid.*` files hold code it should not, and `.snap` files capture the
/// diagnostic output. The harness reads them as text — they are never imported,
/// bundled, or executed — so the deliberately unusual code in them is test data,
/// not source, and no lint rule applies. The `tests/specs/` ancestor scopes the
/// exemption so an ordinary `src/valid.ts` (no spec ancestor) stays checked.
pub fn is_linter_spec_fixture(path: &Path) -> bool {
    if !has_tests_specs_ancestor(path) {
        return false;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.contains(".snap.") || name.ends_with(".snap") {
        return true;
    }
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    stem == "valid" || stem == "invalid"
}

/// True when `path` has a `specs` segment whose immediately-preceding segment is
/// a test root (`tests`, `test`, or a `tests-`/`test-` prefixed variant), i.e.
/// the `tests/specs/` shape. Segment (not substring) matching keeps an unrelated
/// `src/specs/` (no test-root parent) from qualifying.
fn has_tests_specs_ancestor(path: &Path) -> bool {
    let segments: Vec<&str> = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    segments.windows(2).any(|pair| {
        pair[1] == "specs"
            && (pair[0] == "tests"
                || pair[0] == "test"
                || pair[0].starts_with("tests-")
                || pair[0].starts_with("test-"))
    })
}

/// True when any `Normal` path segment equals one of `names`. Segment (not
/// substring) matching is what keeps `src/appconfig/` from matching `config`
/// and `src/mysamples/` from matching `samples`.
fn has_path_segment(path: &Path, names: &[&str]) -> bool {
    path.components().any(|c| {
        matches!(c, std::path::Component::Normal(s) if s.to_str().is_some_and(|seg| names.contains(&seg)))
    })
}

/// Directory names where dev-only tooling lives and rules that exempt
/// "not shipped in the published package" code (e.g. `no-extraneous-import`)
/// are relaxed. The broad set: build/CI scripts, demonstration code,
/// generator scaffold templates, performance benchmark suites, and the Nuxt
/// `devtools/` UI integration (bundled into the devtools iframe, never the
/// published package). Matched as exact path segments.
const AUX_DIR_SEGMENTS: &[&str] = &[
    "scripts",
    "bin",
    "config",
    "migrations",
    "samples",
    "samples-dev",
    "examples",
    "example-apps",
    "playground",
    "playgrounds",
    "devtools",
    "templates",
    "template",
    "scaffold",
    "boilerplate",
    "benchmarks",
    "bench",
    "perf",
    "perf-testing",
    "performance",
    "performance-tests",
    "__performance_tests__",
];

/// True when `path` lives under any auxiliary (non-shipped) directory: build
/// scripts, config/migrations, demonstration samples/examples, or generator
/// scaffold templates. The broad superset consumed by `no-extraneous-import`;
/// narrower rules use [`is_developer_script_path`] instead. Segment match.
pub fn is_aux_dir_path(path: &Path) -> bool {
    has_path_segment(path, AUX_DIR_SEGMENTS)
}

/// True when any path segment is cargo-fuzz's `fuzz_targets/` directory. In a
/// libfuzzer-sys target, `panic!` is the deliberate crash-signaling mechanism
/// the fuzzer catches, so panic/abort rules exempt these files.
pub fn is_fuzz_targets_path(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str() == "fuzz_targets")
}

/// Directory segments a fuzzing toolchain roots its harness sources at.
/// `fuzz_targets` is cargo-fuzz's; `fuzz`/`fuzzing`/`fuzz-afl` are the crate
/// directories the rest of the ecosystem uses — cargo-fuzz's own `fuzz/`
/// crate, AFL's `fuzz-afl/`, and the `fuzz/` convention shared by jsfuzz,
/// `@jazzer.js/core` and the Atheris/OSS-Fuzz JS integrations.
const FUZZ_HARNESS_SEGMENTS: &[&str] = &["fuzz", "fuzzing", "fuzz-afl", "fuzz_targets"];

/// True when `path` lives under a fuzzing harness directory. Each file there is
/// a build root: the fuzzer compiles it on its own and calls its entry point
/// with generated input, so nothing imports it and nothing is meant to — which
/// is what reachability rules need to know before concluding "never imported".
///
/// Broader than [`is_fuzz_targets_path`], which answers the narrower cargo-fuzz
/// question the panic/abort rules ask. Segment match, so `fuzzy/` does not
/// qualify.
pub fn is_fuzz_harness_path(path: &Path) -> bool {
    has_path_segment(path, FUZZ_HARNESS_SEGMENTS)
}

/// Directory names that hold one-off data/schema migration scripts (TypeORM,
/// Knex, Prisma, Umzug, Rails-style). Matched as exact path segments, so
/// `src/migrations/` matches but `src/migrationsHelper.ts` (a `migrationsHelper`
/// segment) does not.
const MIGRATION_DIR_SEGMENTS: &[&str] = &["migrations", "migrate"];

/// True when `path` lives under a migrations directory (a `migrations`/`migrate`
/// path segment). Migrations process rows per-row by design (memory bounds,
/// per-row transaction control, progress reporting), so rules that target the
/// hot-path application code (e.g. N+1) exempt them. Segment match keeps an
/// unrelated `src/migrationsHelper.ts` from matching.
pub fn is_migration_dir_path(path: &Path) -> bool {
    has_path_segment(path, MIGRATION_DIR_SEGMENTS)
}

/// True when `path` lives under a `rustc`/`compiletest`-style compiler-test
/// fixture directory that appears directly after a `tests` segment: `ui`,
/// `compile-fail`, or `compile_fail`. Each `.rs` scenario is paired with a
/// sibling `.stderr` holding the expected compiler output (e.g.
/// `tests/ui/untagged-struct.rs`, `proptest-derive/tests/compile-fail/E0002-no-unions.rs`).
/// The convention names scenarios in kebab-case to mirror the hyphenated
/// error-message style, so filename-convention checks exempt them. Segment match
/// keeps an unrelated `src/ui/` from matching unless it sits under `tests/`.
pub fn is_rust_ui_test_fixture(path: &Path) -> bool {
    let mut seen_tests = false;
    for component in path.components() {
        if let std::path::Component::Normal(segment) = component {
            if segment == "tests" {
                seen_tests = true;
            } else if seen_tests
                && matches!(
                    segment.to_str(),
                    Some("ui" | "compile-fail" | "compile_fail")
                )
            {
                return true;
            }
        }
    }
    false
}

/// True when `path` is a `trybuild` proc-macro test fixture: an `.rs` file under
/// a `tests/<suite>/pass/` or `tests/<suite>/fail/` directory sequence (e.g.
/// `tests/from_ref/pass/reference-types.rs`). `trybuild` compiles each fixture as
/// a standalone crate and uses its filename as the test-scenario identifier, so
/// the convention names scenarios in kebab-case to mirror compiler error-message
/// style. The `tests/<suite>/` prefix is required — a `pass`/`fail` segment must
/// follow a `tests` segment with exactly one suite component between them — so an
/// unrelated `src/pass/` or a bare `tests/pass/` (no suite dir) stays checked.
pub fn is_rust_trybuild_fixture(path: &Path) -> bool {
    let segments: Vec<&str> = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    segments
        .windows(3)
        .any(|window| window[0] == "tests" && matches!(window[2], "pass" | "fail"))
}

/// True when `path` lives under a Cargo `examples/` directory or a disabled
/// variant of one. Matches a path segment equal to `examples`, or an
/// `examples`-prefixed/suffixed variant delimited by `_` — `examples_disabled`,
/// `disabled_examples`, `examples_old` — which projects use to park reference
/// examples outside the active Cargo build. Files there are illustrative example
/// code (compiled as individual example targets when active), where kebab-case
/// stems are the standard Rust convention and `.unwrap()` is idiomatic for
/// brevity. The `_`-delimited token requirement keeps an unrelated
/// `src/examplesHelper.rs` from matching.
pub fn is_cargo_example_path(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(c, std::path::Component::Normal(s)
            if s.to_str().is_some_and(is_examples_segment))
    })
}

/// True when a single path segment names a Cargo `examples` directory or a
/// disabled variant: exactly `examples`, an `examples_`-prefixed segment, or an
/// `_examples`-suffixed segment.
fn is_examples_segment(seg: &str) -> bool {
    seg == "examples" || seg.starts_with("examples_") || seg.ends_with("_examples")
}

/// True when `path` sits outside a package's `src/`, under an `examples/` (or a
/// disabled variant, see [`is_examples_segment`]), `benches/` or `tests/`
/// directory. Cargo compiles each file there into a crate of its own, and a
/// parked `examples_disabled/` is compiled into nothing at all, so no consumer
/// that links the package can name their `pub` items. The whole subtree counts,
/// not just the target file: `tests/common/mod.rs` is a module of an
/// integration-test crate.
///
/// A directory of the same name inside `src/` is an ordinary module —
/// `src/tests/helper.rs`, `src/examples/mod.rs` — whose items are as reachable
/// as any other, so a `src` segment before the match disqualifies the path.
pub fn is_cargo_non_library_target_dir_path(path: &Path) -> bool {
    cargo_non_library_target_segment(path).is_some()
}

/// True when `path` sits under a Cargo `tests/` directory outside the package's
/// `src/`. Cargo compiles every file there into an integration-test crate that
/// only `cargo test` builds, so nothing in it reaches a release binary and no
/// `#[cfg(test)]` attribute is needed — or even possible — to say so.
///
/// The whole subtree counts, so a shared `tests/common/mod.rs` qualifies as much
/// as the `tests/it.rs` target that declares it. Narrower than
/// [`is_cargo_non_library_target_dir_path`], which also answers for `examples/`
/// and `benches/`: those ship as runnable demos and benchmarks, not as test-only
/// code.
pub fn is_cargo_test_target_dir_path(path: &Path) -> bool {
    cargo_non_library_target_segment(path) == Some("tests")
}

/// True when `path` is under a `benches/` directory outside `src/`.
/// Only `cargo bench` builds it.
/// A module of `src/` named after benchmarks ships.
pub fn is_cargo_bench_target_dir_path(path: &Path) -> bool {
    cargo_non_library_target_segment(path) == Some("benches")
}

/// The `examples`/`benches`/`tests` segment naming the Cargo non-library target
/// directory `path` belongs to. `None` when a `src` segment comes first (an
/// ordinary module such as `src/tests/helper.rs`) or when the path names none of
/// them.
fn cargo_non_library_target_segment(path: &Path) -> Option<&str> {
    for component in path.components() {
        let std::path::Component::Normal(segment) = component else {
            continue;
        };
        let Some(segment) = segment.to_str() else {
            continue;
        };
        if segment == "src" {
            return None;
        }
        if segment == "benches" || segment == "tests" || is_examples_segment(segment) {
            return Some(segment);
        }
    }
    None
}

/// True when `path` is a Cargo binary target file: a file sitting directly in a
/// `src/bin/` directory (the immediate parent is `bin` and the directory above
/// it is `src`, e.g. `src/bin/stdio-fixture.rs` or a workspace member's
/// `crates/foo/src/bin/my-tool.rs`). Cargo turns each such file into a binary
/// target whose name is the file stem (`cargo run --bin stdio-fixture`), so
/// kebab-case stems are the standard Rust community convention and
/// filename-convention checks exempt them. The `src` grandparent is required, so
/// an unrelated `bin/tool.rs` not under `src/` stays checked; and only files
/// directly in `src/bin/` qualify — a file nested deeper (`src/bin/foo/helper.rs`)
/// is a module of a directory-based binary and must still follow snake_case.
pub fn is_cargo_bin_target_path(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if parent.file_name().and_then(|n| n.to_str()) != Some("bin") {
        return false;
    }
    parent
        .parent()
        .and_then(|gp| gp.file_name())
        .and_then(|n| n.to_str())
        == Some("src")
}

/// True when `path` is a Cargo benchmark target file: a file sitting directly in
/// a `benches/` directory (the immediate parent is `benches`, e.g.
/// `benches/my-bench.rs` or a workspace member's `crates/foo/benches/io.rs`).
/// Cargo auto-discovers each such file as a benchmark target whose name is the
/// file stem (`cargo bench --bench my-bench`); benchmark target names are
/// freely-chosen identifiers that conventionally use kebab-case like Cargo crate
/// names, so filename-convention checks exempt them. Only files directly in
/// `benches/` qualify — a file nested deeper (`benches/my_bench/helper.rs`) is a
/// module of a directory-based benchmark and must still follow snake_case.
pub fn is_cargo_bench_target_path(path: &Path) -> bool {
    path.parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        == Some("benches")
}

/// True when `path` is a Cargo integration-test target file: a file sitting
/// directly in a `tests/` directory (the immediate parent is `tests`, e.g.
/// `tests/multi-autodrop.rs` or a workspace member's `crates/foo/tests/io.rs`).
/// Cargo auto-discovers each such file as an integration-test target whose name
/// is the file stem (`cargo test --test multi-autodrop`); integration-test
/// target names are freely-chosen identifiers that conventionally use kebab-case
/// like Cargo crate names, so filename-convention checks exempt them. Only files
/// directly in `tests/` qualify — a file nested deeper (`tests/common/mod.rs`,
/// `tests/helpers/foo-bar.rs`) is a shared helper module and must still follow
/// snake_case.
pub fn is_cargo_integration_test_target_path(path: &Path) -> bool {
    path.parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        == Some("tests")
}

/// True for files under a developer-only directory (`scripts/`, `bin/`,
/// `migrations/`). One-off data-processing and migration scripts trade
/// readability for getting the job done; this is the narrow subset of
/// [`is_aux_dir_path`] used where exempting config/examples would be wrong
/// (e.g. `nested-control-flow`). Segment match.
pub fn is_developer_script_path(path: &Path) -> bool {
    has_path_segment(path, &["scripts", "bin", "migrations"])
}

/// Benchmark-harness directory names, matched as exact path segments so
/// `benches-old/` or `workbench/` do not qualify.
const BENCHMARK_DIR_SEGMENTS: &[&str] = &["benches", "bench", "benchmark", "benchmarks"];

/// Directory names that hold only tests, as whole path segments.
const TEST_DIR_SEGMENTS: &[&str] = &[
    "tests",
    "test",
    "__tests__",
    "spec",
    "fixtures",
    "e2e",
    "mocks",
    "__mocks__",
];

/// True when a directory of `path` is named for tests.
/// The file name is not read.
/// SQL names no test file.
/// `migrations/V7__reset_speed_test.sql` is a migration.
pub fn is_in_test_directory(path: &Path) -> bool {
    path.parent()
        .is_some_and(|dir| has_path_segment(dir, TEST_DIR_SEGMENTS))
}

/// True when a directory of `path` is named for benchmarks.
/// The file name is not read, as in [`is_in_test_directory`].
pub fn is_in_benchmark_directory(path: &Path) -> bool {
    path.parent()
        .is_some_and(|dir| has_path_segment(dir, BENCHMARK_DIR_SEGMENTS))
}

/// True when `path` is a benchmark source file: a [`BENCHMARK_DIR_SEGMENTS`]
/// directory segment, a file stem carrying a `_bench`/`-bench` marker (e.g.
/// `parse_bench.rs`), a `.bench.` filename infix (e.g. `parse.bench.ts`), or a
/// file whose stem is exactly `bench` or `benchmark` (e.g. Turf's per-package
/// `bench.ts`). A benchmark harness measures and prints; it is never published
/// and never imported, so rules about shipped product code do not apply to it.
pub fn is_benchmark_path(path: &Path) -> bool {
    if has_path_segment(path, BENCHMARK_DIR_SEGMENTS) {
        return true;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.contains(".bench.") {
        return true;
    }
    let stem = name.split('.').next().unwrap_or("");
    stem == "bench" || stem == "benchmark" || stem.ends_with("_bench") || stem.ends_with("-bench")
}

/// Top-level directory names that hold CLI tools, build/automation scripts, and
/// benchmark harnesses run directly (by Node, a build runner, or a shell),
/// never `import`-ed as library modules. Matched only at the project root, so a
/// nested `src/scripts/` library helper does not qualify.
const TOP_LEVEL_SCRIPT_DIRS: &[&str] = &[
    "scripts",
    "bin",
    "tools",
    "examples",
    "example-apps",
    "benchmark",
    "benchmarks",
];

/// True when `path` lives under a top-level CLI/automation entry directory of
/// the project (e.g. `<root>/scripts/precompile.mjs`, `<root>/bin/cli.ts`).
/// These files are executed directly, never imported, so concerns that only
/// apply to importable library modules (dead exports, top-level side effects
/// blocking tree-shaking) do not apply to them. Anchoring on the project root
/// keeps a nested `src/scripts/util.ts` library module from being exempted.
pub fn is_top_level_script_dir_path(path: &Path, project_root: &Path) -> bool {
    let canon_path = canonicalize_cached(path);
    let canon_root = canonicalize_cached(project_root);
    let Ok(rel) = canon_path.strip_prefix(&canon_root) else {
        return false;
    };
    rel.components()
        .next()
        .and_then(|c| c.as_os_str().to_str())
        .is_some_and(|first| TOP_LEVEL_SCRIPT_DIRS.contains(&first))
}

/// True when `path` lives under a top-level `resources/` directory of the
/// project (e.g. `<root>/resources/build-npm.ts`). A `resources/` directory at
/// the project root holds build-time tooling — compiler-API scripts, npm
/// package build scripts, benchmark harnesses — that runs at dev/CI time and
/// never ships in the published package, so importing a devDependency from it is
/// correct. Anchoring on the project root is deliberate: a nested
/// `src/resources/` is runtime application code, and its dependency imports stay
/// checked.
pub fn is_top_level_resources_dir_path(path: &Path, project_root: &Path) -> bool {
    let canon_path = canonicalize_cached(path);
    let canon_root = canonicalize_cached(project_root);
    let Ok(rel) = canon_path.strip_prefix(&canon_root) else {
        return false;
    };
    rel.components()
        .next()
        .and_then(|c| c.as_os_str().to_str())
        .is_some_and(|first| first == "resources")
}

/// True for build/codegen scripts: files under a `scripts/` or `config/`
/// directory, or a root-level `build`/`bundle` script (e.g. `build.ts`,
/// `bundle.mjs`) sitting directly in `project_root`. Both run at dev/CI time
/// and are not part of the shipped bundle, so importing a devDependency from
/// them is correct.
pub fn is_build_script_path(path: &Path, project_root: &Path) -> bool {
    has_path_segment(path, &["scripts", "config"]) || is_root_level_build_script(path, project_root)
}

/// True when `path` is a `build`/`bundle` script (stem `build` or `bundle`
/// with a JS/TS extension) sitting directly in `project_root`, rather than
/// under `src/` or any other subdirectory. Scoping to the project root keeps
/// a shipped `src/build.ts` from being mistaken for a tooling script.
fn is_root_level_build_script(path: &Path, project_root: &Path) -> bool {
    if path.parent() != Some(project_root) {
        return false;
    }
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs")
    ) && (stem == "build" || stem == "bundle")
}

/// True for a Cargo build script: a file named `build.rs`. Cargo compiles and
/// runs it at build time (single-threaded, with Cargo-set env vars guaranteed
/// present), so it is not the crate's runtime code.
pub fn is_rust_build_script(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()) == Some("build.rs")
}

/// True for a Gulp task file: a file whose stem is `gulpfile` (`gulpfile.js`,
/// `gulpfile.mjs`, `gulpfile.cjs`, `gulpfile.ts`, …). Gulp orchestrates a build
/// through Vinyl file-object streams whose `.pipe()` is a distinct API from
/// Node's `Readable`/`Writable` streams, so stream-pipe heuristics don't apply.
pub fn is_gulpfile(path: &Path) -> bool {
    path.file_stem().and_then(|s| s.to_str()) == Some("gulpfile")
        && matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs")
        )
}

/// True for demonstration code under `samples/`, `sample/`, `samples-dev/`,
/// `examples/`, `example/`, `example-apps/`, `demo/`, or `demos/`. Compiled and
/// run at dev time to show library usage; it never ships in the published
/// package. (A component library's `components/**/demo/` files are documentation
/// examples that legitimately import devDependencies — issue #1563.)
pub fn is_sample_dir_path(path: &Path) -> bool {
    has_path_segment(
        path,
        &[
            "samples",
            "sample",
            "samples-dev",
            "examples",
            "example",
            "example-apps",
            "demo",
            "demos",
        ],
    )
}

/// True for source files housed in a scaffold CLI's template directory
/// (`template/`, `templates/`, `scaffold/`, `boilerplate/`). A scaffold tool
/// (create-react-app, create-t3-app, `create-vite`, …) assembles these template
/// files — drawn from different subdirectories — into the generated project,
/// where cross-file relative imports resolve. Before assembly, those imports
/// point at not-yet-colocated siblings, so path-resolution rules must skip them.
/// Narrower than [`is_aux_dir_path`] on purpose: it omits `config`/`scripts`/
/// `migrations`/`examples`, where an unresolved relative import is still a real
/// error. Segment match.
pub fn is_scaffold_template_path(path: &Path) -> bool {
    has_path_segment(path, &["template", "templates", "scaffold", "boilerplate"])
}

/// True for files under a static-asset directory (`public/`, `static/`,
/// `assets/`). These are the conventional locations for files served verbatim
/// by the web server — vanilla `<script>`-loaded browser scripts, not ES
/// modules. A bundler never processes them, so module-only concerns such as
/// tree-shaking do not apply. Segment match keeps `src/publicApi/` and
/// `src/assetsLoader/` from matching.
pub fn is_browser_asset_dir_path(path: &Path) -> bool {
    has_path_segment(path, &["public", "static", "assets"])
}

/// Directory segments that hold bundler output: the conventional roots a
/// Vite/Rollup/webpack/Next/Nuxt build writes to, plus the static-asset dirs
/// such bundles are commonly checked in under. Segment match.
const BUILD_OUTPUT_SEGMENTS: &[&str] = &[
    "dist", "build", "out", ".output", ".next", ".nuxt", "public", "static", "assets",
];

/// True for a content-hash-named bundler artifact in a build-output location: a
/// filename of the form `<name>-<contenthash>.<ext>` (Vite/Rollup/webpack's
/// `[name]-[hash].[ext]` convention, e.g. `index-CJXmzTYg.js`,
/// `vendor-a1b2c3d4.css`) for a built asset extension, sitting under a
/// build-output directory (`dist`/`build`/`out`/`.output`/`.next`/`.nuxt`) or a
/// static-asset directory (`public`/`static`/`assets`) where such bundles are
/// checked in. Both signals are required: a hand-written `foo-bar.js` in `src/`
/// has no build-output segment, and a non-hash file in `public/` (e.g.
/// `public/widget.js`) has no content-hash suffix, so neither is matched. These
/// are generated, never hand-edited, so the engine skips them for every rule.
pub fn is_build_artifact_path(path: &Path) -> bool {
    if !has_path_segment(path, BUILD_OUTPUT_SEGMENTS) {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if !matches!(ext, "js" | "mjs" | "cjs" | "css") {
        return false;
    }
    let Some((_, hash)) = stem.rsplit_once('-') else {
        return false;
    };
    has_content_hash_shape(hash)
}

/// True when `segment` looks like a bundler content hash rather than a
/// hand-written name component: at least 8 characters, all in the base64url/hex
/// charset `[A-Za-z0-9_-]`, and either containing a digit or mixing upper- and
/// lowercase letters. A lowercase-only word such as `helper` or `bar` never
/// matches, so `foo-bar.js` and `web-streams.js` stay hand-written.
fn has_content_hash_shape(segment: &str) -> bool {
    if segment.len() < 8 {
        return false;
    }
    if !segment
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return false;
    }
    let has_digit = segment.bytes().any(|b| b.is_ascii_digit());
    let has_upper = segment.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = segment.bytes().any(|b| b.is_ascii_lowercase());
    has_digit || (has_upper && has_lower)
}

/// True when `path` lives under a `__mocks__/` directory, the Jest/Vitest
/// manual-mock convention. These files are auto-loaded by the test runner to
/// replace a module during tests; they import the package they mock and other
/// test-only dependencies, and never ship in the published package. Segment
/// match keeps an unrelated `src/my__mocks__data/` from matching.
pub fn is_auto_mock_dir_path(path: &Path) -> bool {
    has_path_segment(path, &["__mocks__"])
}

/// True when `path` lives under a `mock`, `mocks`, `__mocks__`, `fixtures`,
/// `__fixtures__`, `__testfixtures__`, or `syntax-tests` directory: the
/// conventional homes for test mock objects and fixture data. Value-level mocks
/// of a runtime config object mirror that object's camelCase property names
/// (`hasPluginDependencies`), and fixture constants are scenario data, not
/// application-wide compile-time invariants — so naming conventions that require
/// SCREAMING_SNAKE_CASE for top-level constants do not apply (issue #1591).
/// `__testfixtures__` is jscodeshift's standard fixture directory: its
/// `*.input.tsx`/`*.output.tsx` files are sample source a codemod transforms,
/// importing packages the codemod host package does not depend on by design
/// (issue #2115). `syntax-tests` is the convention used by syntax-highlighter
/// projects (e.g. bat's `tests/syntax-tests/source/<Lang>/example.ts`): one
/// sample file per language exercising language constructs for the highlighter
/// to render, with deliberately unused declarations and no imports/exports/
/// consumers (issue #1315). Segment match keeps an unrelated `src/mockingbird/`
/// or `src/fixturesHelper.ts` from matching.
pub fn is_mock_or_fixture_dir_path(path: &Path) -> bool {
    has_path_segment(
        path,
        &[
            "mock",
            "mocks",
            "__mocks__",
            "fixtures",
            "__fixtures__",
            "__testfixtures__",
            "syntax-tests",
        ],
    )
}

/// Test-suite directory segments: the roots a test runner discovers specs and
/// their scaffolding under. Matched as whole path segments, so `src/contest/`
/// and `src/latest/` are not test suites.
const TEST_SUITE_DIR_SEGMENTS: &[&str] = &["test", "tests", "__tests__", "regression"];

/// True when `path` is test scaffolding by its path alone: it carries a
/// `.test.`/`.spec.` filename infix, sits under a test-suite directory
/// ([`TEST_SUITE_DIR_SEGMENTS`]), or sits under a mock/fixture directory
/// ([`is_mock_or_fixture_dir_path`]).
///
/// Such a file is exercised by the test runner and never shipped as production
/// source, so it may mirror the exact camelCase/PascalCase symbol it tests
/// instead of the production filename convention, and may carry test-only name
/// markers (`_test`/`_spec` suffixes, `issue-NNNN-` regression prefixes,
/// `@<version>` suite discriminators). The three signals are one question — "is
/// this file test scaffolding?" — so they answer it in one place: a `.test.`
/// file co-located in `src/` and a suffix-less fixture under `test/` are the
/// same kind of file and must get the same verdict.
pub fn is_test_scaffolding_path(path: &Path) -> bool {
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    file_name.contains(".test.")
        || file_name.contains(".spec.")
        || has_path_segment(path, TEST_SUITE_DIR_SEGMENTS)
        || is_mock_or_fixture_dir_path(path)
}

/// True when `path` lives under a `testing/` directory, the test-infrastructure
/// convention (popularised by bulletproof-react) for housing test utilities,
/// mock handlers, test setup files, and test-data generators co-located with
/// source. These files are loaded only by the test runner, never bundled into
/// production code, so they legitimately import test-only devDependencies.
/// Segment match keeps an unrelated `src/testingLibraryWrapper.ts` from matching.
pub fn is_test_infra_dir_path(path: &Path) -> bool {
    has_path_segment(path, &["testing"])
}

/// True when `path` lives under a `client/` directory — the RSC convention for a
/// client-only module subtree. A `"use client"` directive on a JSX-literal-free
/// module here is a bundle-isolation guard (it keeps the subtree out of the
/// server bundle for importers), not a sign the module itself calls a hook, so
/// [`react-no-use-client-without-client-api`](crate::rules::react_no_use_client_without_client_api)
/// only relies on this to exempt modules that render no JSX — a stray directive
/// on a module that renders a JSX literal (`client/Button.tsx`) is still
/// flagged. Segment match keeps `src/client-utils/` and `src/myclient.ts` from
/// matching.
pub fn is_in_client_boundary_dir(path: &Path) -> bool {
    has_path_segment(path, &["client"])
}

/// True for a test file that never ships in the published package: one under a
/// `__tests__/`, `__testUtils__/`, `test/`, `tests/`, `vitest/`, or `e2e/`
/// directory, one carrying a `.test.`/`.spec.`/`.setup.`/`.tp.` infix, one whose
/// whole stem is `test`/`spec` (a co-located `endOfWeek/test.ts`) or a test-runner setup-file
/// name (`test-setup`, `setup-tests`, `setupTests`, …), or one whose name starts
/// with a test-runner tooling prefix (`vitest-`/`jest-`, e.g.
/// `vitest-custom-reporter.ts`). Consumed by `no-extraneous-import` to allow
/// test-only devDependency imports.
pub fn is_extraneous_test_file(path: &Path) -> bool {
    let path_str = path.to_string_lossy();
    let is_marked = path_str.contains("__tests__")
        || path_str.contains("__testUtils__")
        || path_str.contains(".test.")
        || path_str.contains(".spec.")
        || path_str.contains(".setup.")
        || path_str.contains("/test/")
        || path_str.contains("/tests/")
        || path_str.contains("/vitest/")
        || path_str.contains("/e2e/");
    is_marked
        || has_test_file_stem(path)
        || has_test_setup_file_stem(path)
        || has_type_probe_infix(path)
        || has_test_framework_tooling_prefix(path)
}

/// Test-runner global setup files whose whole name (minus extension) matches a
/// well-known setup-file convention — `test-setup`, `setup-tests`, `setup-test`,
/// or `setupTests` (case-insensitive). Vitest/Jest reference these via
/// `setupFiles`/`setupFilesAfterEach` in their config; they live at a package
/// root rather than under a recognized test directory (e.g. TanStack Query's
/// `packages/*/test-setup.ts`), so the directory- and infix-based checks miss
/// them. They run only inside the test runner and never ship in the published
/// package, so importing a test-only devDependency from them is correct
/// (issue #2118). The `vitest.setup`/`jest.setup`/`*.setup.*` forms already
/// match the `.setup.` infix; the `vitest-setup`/`jest-setup` forms already
/// match the tooling prefix — this covers the remaining hyphen/camelCase names.
fn has_test_setup_file_stem(path: &Path) -> bool {
    const SETUP_FILE_STEMS: &[&str] = &["test-setup", "setup-tests", "setup-test", "setuptests"];
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs")
    ) && SETUP_FILE_STEMS.contains(&stem.to_ascii_lowercase().as_str())
}

/// True when the file name starts with a known test-framework tooling prefix
/// (`vitest-`/`jest-`, e.g. `vitest-custom-reporter.ts`, `jest-setup.ts`).
/// Such files are test-runner infrastructure (custom reporters, environments,
/// setup) consumed only by the test runner and never shipped in the published
/// package, so importing a devDependency from them is correct.
fn has_test_framework_tooling_prefix(path: &Path) -> bool {
    const TEST_FRAMEWORK_PREFIXES: &[&str] = &["vitest-", "jest-"];
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            TEST_FRAMEWORK_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
}

/// Co-located test files whose entire name (minus extension) is `test` or
/// `spec` — e.g. `src/endOfWeek/test.ts`.
fn has_test_file_stem(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs")
    ) && (stem == "test" || stem == "spec")
}

/// True when the file name carries a `.stories.` or `.story.` infix and a
/// JS/TS/MDX extension (e.g. `Button.stories.tsx`, `Header.story.js`,
/// `Intro.stories.mdx`), the Storybook story-file convention. Storybook
/// discovers these by the `stories: ["**/*.stories.@(ts|tsx|js|jsx|mdx)"]`
/// glob in `.storybook/main.*` and loads them at runtime — nothing `import`s
/// them, so the import-graph BFS cannot reach them, yet they are real entry
/// points, not dead code. The extension gate keeps an asset like
/// `Button.stories.css` (matched by a CSS tool, not Storybook's loader) out.
pub fn is_storybook_story(path: &Path) -> bool {
    if !matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mdx")
    ) {
        return false;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.contains(".stories.") || name.contains(".story."))
}

/// True when any path segment equals exactly `.storybook` — the Storybook
/// configuration directory. Storybook loads `.storybook/main.*`,
/// `.storybook/preview.*`, and `.storybook/manager.*` by convention from this
/// directory at builder startup; nothing `import`s them, so the import-graph
/// BFS cannot reach them, yet they are real entry points, not dead code.
pub fn is_storybook_config_dir(path: &Path) -> bool {
    has_path_segment(path, &[".storybook"])
}

/// True when the file name carries a `.test-d.` infix (e.g.
/// `Component.test-d.tsx`), the tsd type-testing convention for files that
/// live beside their source rather than in a `test-d/` directory.
pub fn has_test_d_infix(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().contains(".test-d."))
}

/// True when the file name carries a `.types-test.` infix (e.g.
/// `and.types-test.ts`), the spelling projects use for tsd-style type tests
/// that live beside their source rather than in a `test-d/` directory.
fn has_types_test_infix(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().contains(".types-test."))
}

/// True when the file name carries a `.tp.` infix (e.g. `test.tp.ts`), the
/// date-fns type-probe convention. Type-probe files exist solely to assert that
/// the public API type-checks; they are never shipped or run as runtime code, so
/// they are test files like the tsd `.test-d.` convention.
pub fn has_type_probe_infix(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().contains(".tp."))
}

/// A Rust/TS test-support *module file* whose stem is a canonical
/// test-scaffolding name (`test_helpers`, `test_utils`). This is the
/// snake_case single-file form of the already-recognized `test-helpers/` /
/// `test-helper/` directory convention: such a module is gated
/// `#[cfg(test)] mod …;` (or imported only from tests) and ships nothing,
/// so its types have no production API boundary.
pub fn is_test_support_module_file(path: &std::path::Path) -> bool {
    matches!(
        path.file_stem().and_then(|s| s.to_str()),
        Some("test_helpers" | "test_utils")
    )
}

/// Directory-segment conventions for tsd/dtslint type-test files — matched as
/// exact path segments (between `/` delimiters). These directories hold files
/// whose sole purpose is asserting type relationships with `expectType` /
/// `expectAssignable` and friends, so the types under test are deliberately the
/// subjects of assertions.
const TYPE_TEST_DIR_SEGMENTS: &[&str] = &[
    "test-d",
    "test-tsd",
    "dtslint",
    "spec-dtslint",
    "__tests_dts__",
];

/// True when `path` is a tsd/dtslint type-test file: one under a type-test
/// directory ([`TYPE_TEST_DIR_SEGMENTS`]) or carrying a
/// `.test-d.`/`.types-test.`/`.tp.` filename infix. A type-test file exists to
/// assert type relationships (`expectType<number>(jsonify(value))`,
/// `ConditionalSimplify<T, Function>`) and carries no runtime behaviour, so the
/// constructs it names — banned wrapper/`Function` types, `any` test vectors,
/// bare `@ts-expect-error` directives, annotated-but-unread callback parameters
/// — are deliberately the subjects or inputs of those assertions; removing them
/// would change what is tested.
/// Narrower than `in_test_dir`: it does NOT cover ordinary `.test.`/`.spec.`
/// unit tests, where those bans still apply.
pub fn is_type_test_file(path: &Path) -> bool {
    has_test_d_infix(path)
        || has_types_test_infix(path)
        || has_type_probe_infix(path)
        || has_path_segment(path, TYPE_TEST_DIR_SEGMENTS)
}

/// Directory-segment conventions for type-compilation tests — matched as exact
/// path segments. A type-compilation test re-exports or annotates the public API
/// purely to confirm it type-checks (`tsc --build`); it carries no runtime
/// `test()`/`it()`/`expect()` calls by design, using type annotations
/// (`const err: QueryError | null = _e`) as compile-time assertions instead.
/// `tsc-build` is the node-mysql2 convention; `type-tests`/`types-tests`/
/// `type-check` are the general names projects give such suites; `typecheck` is
/// the Vue-ecosystem convention (e.g. vue-virtual-scroller's `src/typecheck/`);
/// `test-dts` is the vue/test-utils convention (its `test-dts/` directory holds
/// `.d-test.ts` files of `expectType`/`expectError` compile-time assertions).
const TYPE_COMPILATION_TEST_DIR_SEGMENTS: &[&str] = &[
    "tsc-build",
    "type-tests",
    "types-tests",
    "type-check",
    "typecheck",
    "test-dts",
];

/// True when the file name carries a `.typecheck.` infix (e.g.
/// `generic-composables.typecheck.ts`), the Vue-ecosystem convention for
/// type-compilation-test files that live beside their source rather than in a
/// `typecheck/` directory. Such files annotate the public API purely to confirm
/// it type-checks and are never bundled or run as runtime code.
fn has_typecheck_infix(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().contains(".typecheck."))
}

/// True when the file name carries a `.d-test.` infix (e.g.
/// `shallowMount.d-test.ts`), the vue/test-utils convention for
/// type-compilation-test files that hold `expectType`/`expectError` assertions.
/// Such files exist solely to confirm the public API type-checks and are never
/// bundled or run as runtime code. The surrounding dots keep a bare
/// `d-test.ts` (no leading dot) from matching.
fn has_d_test_infix(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().contains(".d-test."))
}

/// File stems that unambiguously name a compile-time type-assertion suite, e.g.
/// KeystoneJS's `src/types/type-tests.ts`. The plural `-tests` forms are never a
/// runtime module name, so an exact-stem match is safe; bare `typecheck`/
/// `type-check`/`tsc-build` stems are deliberately excluded because they can name
/// a runtime module (a `typecheck.ts` helper), and they remain recognized only as
/// directory segments in [`TYPE_COMPILATION_TEST_DIR_SEGMENTS`].
const TYPE_COMPILATION_TEST_STEMS: &[&str] = &["type-tests", "types-tests"];

/// True when the file stem (basename minus extension) exactly equals a
/// type-compilation-test name ([`TYPE_COMPILATION_TEST_STEMS`]) under a JS/TS
/// extension, e.g. KeystoneJS's `src/types/type-tests.ts`. Such a file is a
/// compile-time type-assertion suite that names the convention in its file stem
/// rather than a parent directory. The stem must match a curated name exactly, so
/// a runtime test file like `widget-tests.ts` (stem `widget-tests`, not in the
/// list) does not match.
fn has_type_compilation_test_stem(path: &Path) -> bool {
    if !matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs")
    ) {
        return false;
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| TYPE_COMPILATION_TEST_STEMS.contains(&stem))
}

/// True when `path` is a type-compilation test: one under a type-compilation-test
/// directory ([`TYPE_COMPILATION_TEST_DIR_SEGMENTS`]), carrying a `.typecheck.`
/// or `.d-test.` filename infix, or whose file stem exactly equals a
/// type-compilation-test name (e.g. KeystoneJS's `src/types/type-tests.ts`).
/// Files there annotate the public API to verify it type-checks and have no
/// runtime test cases or runtime semantics, so checks that demand runtime
/// assertions (e.g. `no-empty-test-file`) or that model runtime behavior of
/// imported modules (e.g. `no-side-effects-in-initialization`'s tree-shaking
/// concern) must not flag them. Segment match keeps an unrelated
/// `src/type-checker/` from matching.
///
/// Deliberately separate from [`is_type_test_file`]: that predicate tells
/// type-ban rules "the banned types named here are deliberate subjects of
/// assertions", whereas this one tells consumers "this file never runs at
/// runtime". Folding these segments into `TYPE_TEST_DIR_SEGMENTS` would silently
/// relax those unrelated type-ban rules for `tsc-build/` files, so the two sets
/// stay distinct.
pub fn is_type_compilation_test_path(path: &Path) -> bool {
    has_typecheck_infix(path)
        || has_d_test_infix(path)
        || has_type_compilation_test_stem(path)
        || has_path_segment(path, TYPE_COMPILATION_TEST_DIR_SEGMENTS)
}

/// True when the file name carries a `.actual.` or `.expected.` infix (e.g.
/// `theme.actual.js`, `color-imports.expected.ts`), the jscodeshift/babel
/// codemod snapshot convention. These files are input/output fixture snapshots
/// read as text by the codemod test harness — never imported, bundled, or
/// executed as modules — so their top-level code is intentional test data. The
/// infix is matched between dots (a leading dot is required), so an ordinary
/// `factual.js` does not match.
pub fn has_codemod_snapshot_infix(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            let lower = name.to_ascii_lowercase();
            lower.contains(".actual.") || lower.contains(".expected.")
        })
}

/// True when the file name carries a `.worklet.` infix (e.g.
/// `DelayLine.worklet.ts`, `gain-processor.worklet.js`), the Web Audio API
/// AudioWorklet processor-module convention. AudioWorklet modules run in a
/// dedicated `AudioWorkletGlobalScope` thread, loaded by the browser via
/// `audioContext.audioWorklet.addModule(url)` — they are never imported by other
/// modules and are never tree-shaken. The spec *requires* their processor to be
/// registered at module top level (`registerProcessor('name', Processor)`, or a
/// library wrapper such as Tone.js's `addToWorklet(src)`), so the top-level call
/// is the module's mandated entry point, not an avoidable initialization side
/// effect. The surrounding dots keep a bare `worklet.ts` (no leading dot) from
/// matching, and the extension gate restricts it to JS/TS modules.
pub fn is_audio_worklet_module(path: &Path) -> bool {
    if !matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs")
    ) {
        return false;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().contains(".worklet."))
}

/// True when the file's basename stem ends with a PascalCase `Tests` or `Spec`
/// suffix (capital `T`/`S`), e.g. `apolloServerTests.ts`, `httpServerSpec.tsx`.
/// This is the test-suite-factory convention: files exporting `describe()`-block
/// factories (`defineIntegrationTestSuiteApolloServerTests`) consumed by real
/// `.test.ts` specs. They carry no `.test.`/`.spec.` infix, so the lowercase
/// substring scan misses them; the suffix is matched case-sensitively to avoid
/// flagging ordinary words like `manifests.ts` or `respec.ts`.
pub fn has_test_suite_factory_suffix(path: &Path) -> bool {
    const TEST_SUFFIXES: &[&str] = &["Tests", "Spec"];
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    if !matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs")
    ) {
        return false;
    }
    TEST_SUFFIXES.iter().any(|suffix| {
        let Some(prefix) = stem.strip_suffix(suffix) else {
            return false;
        };
        // Require a non-empty prefix ending in a lowercase letter or digit so the
        // suffix is a genuine camelCase word boundary (`serverTests`), not the
        // whole stem (`Tests.ts`) or another capitalized token (`HTTPSpec`).
        prefix
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    })
}

/// Strip a build-tool query/hash suffix from a relative or absolute path
/// specifier, returning the bare filesystem path. Vite (and other bundlers)
/// attach an import directive as a query string — `./file.txt?url`,
/// `./worker.js?worker`, `./image.png?raw&inline` — or a hash fragment that the
/// bundler consumes at build time and that is not part of the on-disk path. The
/// file resolver must stat `./file.txt`, not the literal `./file.txt?url`.
///
/// Only relative (`./`, `../`) and absolute (`/`) specifiers are stripped:
/// bare package specifiers never name an on-disk path here and are returned
/// unchanged, so a hypothetical `?` inside one is left intact. The suffix is cut
/// at the first `?` or `#`, whichever comes first, since a query precedes a hash
/// in URL grammar and the bundler treats everything after either as a directive.
#[must_use]
pub fn strip_specifier_query(spec: &str) -> &str {
    if !(spec.starts_with("./") || spec.starts_with("../") || spec.starts_with('/')) {
        return spec;
    }
    let cut = spec.find(['?', '#']).unwrap_or(spec.len());
    &spec[..cut]
}

/// Strips a leading numeric ordering prefix from `file_name` — one or more ASCII
/// digits followed by a single `.`, `_` or `-` separator — returning the
/// remaining file name.
///
/// A leading zero-padded ordering prefix exists because the consumer reads the
/// directory in filename order: Nuxt registers `middleware/01.auth.global.ts`
/// and `plugins/0.setup-users.ts` in filename order, Docusaurus orders sidebar
/// entries by filename (`docs/examples/0010-single-row.js`), and migration
/// runners and parser fixture suites (`0065_comment_newline.rs`) sort
/// lexicographically. The digits are a sort key, not part of the author's chosen
/// name, so the remainder is what a filename convention must be validated
/// against. The prefix shape is the discriminator, so it is recognised wherever
/// it appears rather than in a list of known ordered directories.
///
/// Returns `None` when there are no leading digits, when the digits are not
/// followed by one of the three separators (`01auth.ts`), when nothing follows
/// the separator (`01.`), or when the remainder carries no extension of its own
/// (`0010.js`, `404.js`): there the `.` is the extension separator and the
/// digits are the whole stem — a name in its own right, not a prefix on one.
#[must_use]
pub fn strip_numeric_ordering_prefix(file_name: &str) -> Option<&str> {
    let digits = file_name.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let rest = &file_name[digits..];
    if !matches!(rest.as_bytes().first(), Some(b'.' | b'_' | b'-')) {
        return None;
    }
    let name = &rest[1..];
    if !name.contains('.') {
        return None;
    }
    Some(name)
}

/// True for an import specifier that traverses into a build-output or
/// code-generated directory (`dist`/`build`/`out` bundles, `generated`/
/// `__generated__`/`.prisma`/`prisma`/`gen` codegen output) or `node_modules`,
/// or into a framework build-generated root (`.nuxt`/`.output`/`.nitro` for
/// Nuxt+Nitro, `.next` for Next.js, `.vinxi` for Vinxi-based stacks,
/// `.svelte-kit` for SvelteKit). These artifacts are produced by a build/prepare
/// step (e.g. `nuxt prepare` emits `.nuxt/eslint.config.mjs`), gitignored, and
/// absent in a clean checkout, so an unresolved import into them is expected. The
/// dot-prefixed framework roots cannot be hand-written source, so matching them
/// never masks a real broken path. Segment match over the `/`-split specifier
/// (so `./distance` is NOT a `dist` match).
pub fn is_build_output_specifier(spec: &str) -> bool {
    spec.split('/').any(|seg| {
        matches!(
            seg,
            "dist"
                | "build"
                | "out"
                | "generated"
                | "__generated__"
                | ".prisma"
                | "prisma"
                | "gen"
                | "node_modules"
                | ".nuxt"
                | ".output"
                | ".nitro"
                | ".next"
                | ".vinxi"
                | ".svelte-kit"
        )
    })
}

/// True for an import specifier targeting a framework-generated per-route type
/// module — code-generated at dev/build time, gitignored, and never present in a
/// clean checkout, so resolving it on disk at lint time is expected to fail.
/// Matched by a single `/`-split segment, so both leading markers (`+`, `$`) stay
/// distinctive — ordinary source directories don't start with them, and a
/// substring like `./my+types` or `./$typesfoo` does NOT over-reach. Covers two
/// frameworks:
/// - React Router v7: a `+types` segment (e.g. `./+types/root.ts`), emitted to
///   `.react-router/types/` and resolved through the tsconfig `rootDirs` remap.
/// - SvelteKit: a `$types` segment (e.g. `./$types`, `../foo/$types`), emitted by
///   `svelte-kit sync` to `.svelte-kit/types/<route>/$types.d.ts` and resolved
///   through tsconfig path aliases.
pub fn is_framework_generated_route_types_specifier(spec: &str) -> bool {
    spec.split('/')
        .any(|seg| seg == "+types" || seg == "$types")
}

/// True when `path` is a TypeScript-language source file (`.ts`/`.tsx`/`.mts`/
/// `.cts`), false for plain JavaScript (`.js`/`.jsx`/`.mjs`/`.cjs`) and every
/// other extension. The language enum folds `.jsx` into `Tsx` and skips
/// `.cts`/`.cjs` entirely, so a rule that is meaningful only in TypeScript (its
/// fix relies on a TS-only construct such as `readonly`) cannot tell a plain-JS
/// file apart from a TS one by `ctx.lang` alone — it must consult the extension.
pub fn is_typescript_language_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ts" | "tsx" | "mts" | "cts")
    )
}

/// Collapse `.`/`..` segments in `path` without touching the filesystem. `..`
/// pops the last normal segment; a `..` with nothing left to pop is preserved so
/// a path escaping its base stays observable. Used to compare a resolved import
/// target against a directory that may be absent in a clean checkout (so
/// canonicalizing would fail).
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => pop_parent(&mut out),
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Drops the last name of `out`.
/// A climb above it stays.
fn pop_parent(out: &mut PathBuf) {
    match out.components().next_back() {
        Some(std::path::Component::Normal(_)) => {
            out.pop();
        }
        // A root has no parent: `/..` is `/`.
        Some(std::path::Component::RootDir | std::path::Component::Prefix(_)) => {}
        _ => out.push(".."),
    }
}

/// True when `specifier`, resolved relative to `importer`, lands inside a
/// directory Prisma's client generator emits to (`generator { output = … }` in
/// the nearest `schema.prisma`). That directory is created by `prisma generate`,
/// gitignored, and absent in a clean checkout, so an import into it is expected
/// to be unresolved at lint time. Covers custom output dirs (`./client`,
/// `../custom`) that carry no build-output path segment; the default
/// `node_modules/.prisma/client` is already handled by [`is_build_output_specifier`].
/// Lexical comparison only — the output dir is absent, so canonicalizing fails.
pub fn resolves_into_prisma_output(importer: &Path, specifier: &str, project: &ProjectCtx) -> bool {
    let output_dirs = project.prisma_client_output_dirs(importer);
    if output_dirs.is_empty() {
        return false;
    }
    let Some(base_dir) = importer.parent() else {
        return false;
    };
    let resolved = normalize_lexical(&base_dir.join(specifier));
    output_dirs
        .iter()
        .any(|dir| resolved.starts_with(normalize_lexical(dir)))
}

/// True for an import specifier pointing at a build-time generated file: a
/// final segment ending in `.gen` (e.g. `./routeTree.gen`), a `.gen.` extension
/// stem (e.g. `./routeTree.gen.ts`), or a `.prebuilt.` extension stem (e.g.
/// `./idle.prebuilt.js`). Such files are gitignored and often absent at lint
/// time, yet always present at build/dev time.
pub fn is_generated_file_specifier(spec: &str) -> bool {
    let last = spec.rsplit('/').next().unwrap_or(spec);
    last.ends_with(".gen") || last.contains(".gen.") || last.contains(".prebuilt.")
}

/// Banner phrases that mark a single source file as a verbatim copy of
/// third-party code — matched case-insensitively against a leading comment.
/// "Vendored from" is the conventional marker (e.g. proc-macro2's
/// `// Vendored from rustc-literal-escaper`); "Copied from" is the equivalent
/// phrasing other projects use for the same intent.
const VENDORED_BANNER_PHRASES: &[&str] = &["vendored from", "copied from"];

/// Number of leading lines scanned for a vendored banner. The marker is a
/// file-header convention, so it sits in the first comment block; scanning a
/// small window keeps a passing mention of "copied from" deep in the body from
/// exempting an ordinary file.
const VENDORED_BANNER_SCAN_LINES: usize = 5;

/// True when `source` opens with a vendored-banner comment: one of the first
/// [`VENDORED_BANNER_SCAN_LINES`] lines is a comment (`//`, `#`, `*`, or `/*`)
/// containing a [`VENDORED_BANNER_PHRASES`] marker (e.g.
/// `// Vendored from rustc-literal-escaper v0.0.5`). Such a file is a verbatim
/// copy of third-party code the project intentionally does not modify, so it is
/// not the project's own authored surface.
///
/// Complements the directory-segment [`crate::rules::file_ctx`] `is_vendored`
/// classifier, which only catches files under a `vendor/`/`third_party/`
/// directory; this covers a lone vendored file dropped into `src/`. Content-based
/// (not path-based) by design: the banner is the only reliable signal that a file
/// inside otherwise-authored `src/` is a third-party copy.
pub fn has_vendored_source_banner(source: &str) -> bool {
    source.lines().take(VENDORED_BANNER_SCAN_LINES).any(|line| {
        let trimmed = line.trim_start();
        let is_comment = trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with('*')
            || trimmed.starts_with("/*");
        if !is_comment {
            return false;
        }
        let lower = trimmed.to_ascii_lowercase();
        VENDORED_BANNER_PHRASES
            .iter()
            .any(|phrase| lower.contains(phrase))
    })
}

/// True when `path` matches a framework entry point via FILES, SUFFIXES,
/// ROOT_FILES, or SRC_FILES only — does NOT check dirs. Used by `dead-export`
/// to bail out for framework-specific files even when the user has configured
/// additional entrypoints (which disables the dirs bail-out).
///
/// Consults both the root-detected frameworks and the framework owning `path`
/// via its nearest `package.json`: in a monorepo the framework dependency may be
/// declared only in a nested sub-package (a Next.js playground whose `next` dep
/// is in `playgrounds/next/package.json`), invisible to root-anchored detection.
pub fn is_framework_specific_entry_point(path: &Path, project: &ProjectCtx) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if project.framework_entry_files().any(|entry| entry == name) {
        return true;
    }
    if project
        .framework_entry_file_suffixes()
        .any(|suffix| name.ends_with(suffix))
    {
        return true;
    }

    for fw in project.frameworks_for_path(path) {
        if fw.entry_points.files.iter().any(|entry| entry == name) {
            return true;
        }
        if fw
            .entry_points
            .file_suffixes
            .iter()
            .any(|suffix| name.ends_with(suffix.as_str()))
        {
            return true;
        }
    }

    let Some(root) = project.project_root.as_deref() else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let canon_root = canonicalize_cached(root);

    // A framework's ROOT_FILES stem (Vite's `vite.config`) directly at the
    // project root.
    if canonicalize_cached(parent) == canon_root {
        return project.framework_root_files().any(|entry| entry == stem);
    }

    // A framework's SRC_FILES stem (Vite's `src/main.ts`/`src/index.ts`)
    // sitting directly inside the project's `<root>/src/` directory. The build
    // tool imports it by convention — root `index.html`'s
    // `<script type="module" src="/src/main.ts">` — so no static importer
    // exists, yet the file is the live application entry point.
    if parent.file_name().is_some_and(|n| n == "src")
        && let Some(grandparent) = parent.parent()
        && canonicalize_cached(grandparent) == canon_root
    {
        return project.framework_src_files().any(|entry| entry == stem);
    }

    false
}

/// True when `path` lives under a framework entry_points.dirs directory.
/// Used by `dead-export` to suppress the dirs bail-out only when the user
/// has NOT configured additional entrypoints (backward-compat mode).
///
/// Consults both the root-detected frameworks and the framework owning `path`
/// via its nearest `package.json`, so a file-system-routed directory (Next.js
/// `/app/`, Remix `routes/`) is recognized even when the framework dependency
/// lives only in a nested sub-package, invisible to root-anchored detection.
pub fn is_in_framework_entry_dir(path: &Path, project: &ProjectCtx) -> bool {
    let path_str = path.to_string_lossy().replace('\\', "/");
    if project
        .framework_entry_dirs()
        .any(|dir| path_str.contains(dir))
    {
        return true;
    }
    project.frameworks_for_path(path).iter().any(|fw| {
        fw.entry_points
            .dirs
            .iter()
            .any(|dir| path_str.contains(dir.as_str()))
    })
}

/// True when `path` is a route-parameter file: a `.js`/`.ts` file directly under
/// a `params/` directory (`src/params/integer.ts`). Vue Router places its
/// route-parameter matchers here and consumes their `parser` export by file
/// convention, never through a static import. The per-framework export name is
/// supplied by `RouteMagicExports::param_matchers`.
pub fn is_param_dir_file(path: &Path) -> bool {
    let is_script = matches!(path.extension().and_then(|e| e.to_str()), Some("js" | "ts"));
    if !is_script {
        return false;
    }
    path.parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|dir| dir == "params")
}

/// Dependencies that mark a package as a Nuxt *module* (as opposed to a Nuxt
/// *application*): `@nuxt/kit` provides `defineNuxtModule`, the module authoring
/// API, and `@nuxt/module-builder` is the build tool that compiles a module's
/// `src/runtime/` into shipped library code. Either declared in any dependency
/// section identifies the package as a module.
const NUXT_MODULE_DEPS: &[&str] = &["@nuxt/kit", "@nuxt/module-builder"];

/// True when `path` is Nuxt-module library code: a file under a `runtime/`,
/// a `runtime-*` (e.g. `runtime-utils/`), or a `client/` directory of a package
/// that depends on `@nuxt/kit` or `@nuxt/module-builder`. These are module build
/// directories that the module ships separately from the consuming Nuxt
/// application: the `runtime`/`runtime-*` family (e.g.
/// `src/runtime/composables/usePrefix.ts`, `src/runtime-utils/components/RouterLink.ts`)
/// is compiled by `@nuxt/module-builder`, and `client/` (e.g. Nuxt DevTools'
/// injected client-side app) is built as its own bundle. Nuxt's auto-import is not
/// available in either build, so these files import composables explicitly from
/// `#imports`/`#app`/`nuxt/app` — the Nuxt-blessed virtual modules — and removing
/// those imports breaks compilation.
///
/// Both signals are required: the directory segment alone would exempt every
/// `runtime/`/`client/` directory in any project, and the Nuxt-module dependency
/// alone would exempt the module's application-shaped source. Together they scope
/// the exemption to module build code, keeping a Nuxt *application* (which has no
/// `@nuxt/kit`/`@nuxt/module-builder` dependency) subject to the rule.
pub fn is_nuxt_module_runtime_file(path: &Path, project: &ProjectCtx) -> bool {
    let is_runtime_seg = path.components().any(|c| {
        matches!(c, std::path::Component::Normal(s)
        if s.to_str().is_some_and(|seg| {
            seg == "runtime" || seg == "client" || seg.starts_with("runtime-")
        }))
    });
    if !is_runtime_seg {
        return false;
    }
    project.nearest_package_json(path).is_some_and(|pkg| {
        NUXT_MODULE_DEPS
            .iter()
            .any(|dep| pkg.has_dep_or_engine(dep))
    })
}

/// True when `path` is a Nuxt Nitro server route module: a file directly or
/// transitively under a `server/api/`, `server/routes/`, or `server/middleware/`
/// directory. Nitro's file-system server router consumes the module's
/// `export default` (`defineEventHandler(...)`) by path at build time, never
/// through a static import, so it has no importer but is live — `server/api/`
/// and `server/routes/` register route handlers, `server/middleware/` registers
/// server middleware that runs on every request. The consecutive
/// `server/api` / `server/routes` / `server/middleware` ancestor scopes the
/// exemption to these modules, keeping a same-named `default` export in an
/// ordinary module flaggable. Detection-gated by the caller.
pub fn is_nuxt_server_route_file(path: &Path) -> bool {
    let mut components = path.components();
    while let Some(component) = components.next() {
        if component.as_os_str() == std::ffi::OsStr::new("server")
            && components.clone().next().is_some_and(|next| {
                matches!(
                    next.as_os_str().to_str(),
                    Some("api" | "routes" | "middleware")
                )
            })
        {
            return true;
        }
    }
    false
}

/// True when `path` lives under a Nuxt/Nitro `server/` directory: any file with a
/// `server` path segment (e.g. `server/api/icon.ts`, `server/plugins/db.ts`,
/// `src/runtime/server/api.ts`). Everything under `server/` runs only on the
/// server (Nitro/H3), where `process.env` is always available and the canonical
/// way to read env — `useRuntimeConfig()` is a Vue/app composable concern that
/// does not apply in raw server-runtime code. Broader than
/// [`is_nuxt_server_route_file`], which matches only the file-system-routed
/// subdirectories (`server/api/`, `server/routes/`, `server/middleware/`): this
/// covers the whole server tree, including a Nuxt *module*'s
/// `src/runtime/server/` build directory. Segment match keeps `src/myserver.ts`
/// and `src/serverless/` from matching; callers gate on Nuxt detection so a
/// non-Nuxt `server/` directory stays subject to the rule.
pub fn is_nuxt_server_dir_file(path: &Path) -> bool {
    has_path_segment(path, &["server"])
}

/// True when `path` is a Nuxt client-only module: a file whose basename carries a
/// `.client.` infix before its extension (e.g. `plugins/foo.client.ts`,
/// `components/Map.client.vue`, `plugins/sentry.client.js`). Nuxt's build strips
/// these files entirely from the SSR bundle by naming convention, so they execute
/// only in the browser and never during server rendering — browser globals
/// (`window`, `document`) there are safe by construction. The match is on the
/// stem ending in `.client` (segment, not substring), so a `client/` directory or
/// a `myclient.ts` file does not qualify. Callers gate on Nuxt detection.
pub fn is_nuxt_client_only_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    // Strip the final extension, then require the remaining stem to end in
    // `.client` (e.g. `foo.client.ts` -> stem `foo.client`). `Path::file_stem`
    // removes only the last extension, so `.client.vue` -> `foo.client`.
    Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem == "client" || stem.ends_with(".client"))
}

/// True when `path` is a Nuxt plugin module: a file directly inside a `plugins/`
/// directory (e.g. `plugins/wagmi.ts`, or Nuxt 4's `app/plugins/wagmi.ts`). Nuxt
/// auto-discovers every file in `plugins/` and loads its `export default
/// defineNuxtPlugin(...)` by directory convention at build time, never through a
/// static import, so the `default` export has no importer yet is live. Only files
/// whose immediate parent is `plugins/` qualify, so a nested helper
/// (`plugins/utils/format.ts`) — not itself a registered plugin — stays
/// flaggable. Detection-gated by the caller (Nuxt framework owning the path).
pub fn is_nuxt_plugin_file(path: &Path) -> bool {
    path.parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        == Some("plugins")
}

/// True when `path` is a Nuxt app-level route middleware module: a file with a
/// `middleware` path segment that is not preceded by a `server` segment (e.g.
/// `middleware/auth.ts`, `apps/volt/middleware/route.global.ts`). Nuxt
/// auto-discovers every file under the app `middleware/` directory and consumes
/// its `export default defineNuxtRouteMiddleware(...)` by route convention at
/// build time — `*.global.*` files run on every navigation, the rest when named
/// in `definePageMeta({ middleware })` — never through a static import, so the
/// `default` export has no importer yet is live. The `server` exclusion keeps a
/// `server/middleware/` module (Nitro server middleware, covered by
/// [`is_nuxt_server_route_file`]) on its own server path rather than this
/// app-router one. Detection-gated by the caller (Nuxt framework owning the
/// path).
pub fn is_nuxt_app_middleware_file(path: &Path) -> bool {
    let mut prev: Option<&std::ffi::OsStr> = None;
    for component in path.components() {
        let segment = component.as_os_str();
        if segment == std::ffi::OsStr::new("middleware")
            && prev != Some(std::ffi::OsStr::new("server"))
        {
            return true;
        }
        prev = Some(segment);
    }
    false
}

/// True when `path` is a `vite-plugin-fake-server` mock module: any file under a
/// `mock/` or `mocks/` directory (the plugin's default `include` target, matched
/// as a path segment so the whole subtree counts). The plugin glob-discovers
/// every file in that directory at build/dev time and registers its `export
/// default defineFakeRoute(...)` as mock API endpoints by directory convention,
/// never through a static import, so the `default` export has no importer yet is
/// live. Matched on the directory segment alone; the caller's
/// `vite-plugin-fake-server` dependency gate keeps a plain `mock/` directory in a
/// project without the plugin subject to the rule.
pub fn is_vite_fake_server_mock_file(path: &Path) -> bool {
    has_path_segment(path, &["mock", "mocks"])
}

/// True when `path` is a Nuxt auto-imported file: a file under a `composables/`
/// or `utils/` directory (client-side auto-import) or under a `server/utils/`
/// directory (Nitro server-side auto-import). Nuxt auto-imports every export of
/// these files — composables and utils across the app, `server/utils/` exports
/// into every server route handler — so they are consumed by the auto-import
/// mechanism, never through a static import: every named export is live despite
/// having no importer. Both `composables/` and `utils/` are matched as path
/// segments (covering Nuxt 3's root `utils/`/`composables/` and Nuxt 4's
/// `app/utils/`/`app/composables/`); `server/utils/` files are covered by the
/// same `utils/` segment match. The caller's Nuxt-detection gate keeps these
/// directories subject to the rule in a non-Nuxt project.
pub fn is_nuxt_auto_imported_file(path: &Path) -> bool {
    has_path_segment(path, &["composables", "utils"])
}

/// True when `path` is a Nuxt MCP toolkit server convention file: a file under
/// `server/mcp/tools/`, `server/mcp/resources/`, or `server/mcp/prompts/`
/// (consecutive `server`, `mcp`, then the kind segment). The `@nuxtjs/mcp-toolkit`
/// Nuxt module auto-discovers and registers every module in these directories by
/// file-system convention — analogous to Nuxt's `server/api/` route discovery —
/// invoking each file's `export default defineMcp{Tool,Resource,Prompt}(...)` at
/// runtime, never through a static import, so the `default` export has no importer
/// yet is live. The `server/mcp/` ancestor scopes the exemption to these
/// convention directories; the caller's dependency gate keeps such a layout in a
/// project without the toolkit subject to the rule.
pub fn is_nuxt_mcp_toolkit_file(path: &Path) -> bool {
    let segs: Vec<&str> = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    segs.windows(3).any(|w| {
        w[0] == "server" && w[1] == "mcp" && matches!(w[2], "tools" | "resources" | "prompts")
    })
}

/// True when `path` is the Quasar SSR server entry module: a `server.{js,ts,mjs,mts}`
/// file directly inside a `src-ssr/` directory (e.g. `src-ssr/server.js`). The
/// Quasar CLI reads this module's named exports (`create`, `listen`, `close`,
/// `serveStaticContent`, `injectDevMiddleware`, `renderPreloadTag`) by convention
/// to drive the SSR server lifecycle at runtime, never through a static import, so
/// every export has no importer yet is live. The `src-ssr/` parent and the
/// `server` stem scope the exemption to this entry file, keeping an ordinary
/// `server.ts` elsewhere flaggable. Detection-gated by the caller.
pub fn is_quasar_ssr_entry_file(path: &Path) -> bool {
    if !matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("server.js" | "server.ts" | "server.mjs" | "server.mts")
    ) {
        return false;
    }
    path.parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        == Some("src-ssr")
}

/// Nuxt's conventional auto-loaded directories — those whose files Nuxt's
/// file-system router and auto-import mechanism wire into the app by directory
/// convention at build time, never through a static import: `pages/`
/// (file-system routes), `components/` (auto-imported components),
/// `composables/` and `utils/` (auto-imported app-wide), `layouts/`, `plugins/`,
/// and `middleware/` (route middleware). Matched as path segments, so both the
/// Nuxt 3 (`<root>/pages/`) and Nuxt 4 (`<root>/app/pages/`) layouts are covered.
const NUXT_AUTO_LOADED_DIRS: &[&str] = &[
    "pages",
    "components",
    "composables",
    "utils",
    "layouts",
    "plugins",
    "middleware",
];

/// True when `path` is a Nuxt framework-loaded entry point in a detected Nuxt
/// project: a file under one of Nuxt's conventional auto-loaded directories
/// ([`NUXT_AUTO_LOADED_DIRS`]) or under a `server/api/`/`server/routes/`/
/// `server/middleware/` subtree. Nuxt's file-system router and auto-import
/// mechanism consume these files by directory convention — nothing `import`s
/// them — so the import-graph BFS cannot reach them, yet they are live entry
/// points, not dead code. The Nuxt-detection gate (a `nuxt.config.{ts,js,mjs}`
/// in the file's nearest `package.json` directory, or a `nuxt` dependency) keeps
/// these directory names flaggable in a project that is not Nuxt.
fn is_nuxt_framework_entry(path: &Path, project: &ProjectCtx) -> bool {
    if !has_path_segment(path, NUXT_AUTO_LOADED_DIRS) && !is_nuxt_server_route_file(path) {
        return false;
    }
    project.is_nuxt_for_path(path)
}

/// True when `path` matches an entry point declared by any detected
/// framework. This covers file-based routers, generated route trees, and
/// framework-owned files whose exports/import reachability is implicit.
pub fn is_framework_entry_point(path: &Path, project: &ProjectCtx) -> bool {
    if is_nuxt_framework_entry(path, project) {
        return true;
    }

    let path_str = path.to_string_lossy().replace('\\', "/");
    if project
        .framework_entry_dirs()
        .any(|dir| path_str.contains(dir))
    {
        return true;
    }

    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if project.framework_entry_files().any(|entry| entry == name) {
        return true;
    }
    if project
        .framework_entry_file_suffixes()
        .any(|suffix| name.ends_with(suffix))
    {
        return true;
    }

    // Fall back to the framework owning this file via its nearest package.json:
    // a framework app nested in a subdirectory (a Next.js example under a
    // library's `app/`, a monorepo package) is invisible to the root-anchored
    // `detected_frameworks`. Its `dirs`/`files`/`suffixes` are path-relative,
    // so they identify file-system-routed entry points (Next.js `pages/`,
    // Nuxt `pages/`) regardless of detection depth.
    for fw in project.frameworks_for_path(path) {
        if fw
            .entry_points
            .dirs
            .iter()
            .any(|dir| path_str.contains(dir.as_str()))
        {
            return true;
        }
        if fw.entry_points.files.iter().any(|entry| entry == name) {
            return true;
        }
        if fw
            .entry_points
            .file_suffixes
            .iter()
            .any(|suffix| name.ends_with(suffix.as_str()))
        {
            return true;
        }
    }

    let Some(root) = project.project_root.as_deref() else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    let canon_parent = canonicalize_cached(parent);
    let canon_root = canonicalize_cached(root);
    if canon_parent != canon_root {
        return false;
    }

    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    project.framework_root_files().any(|entry| entry == stem)
}

#[cfg(test)]
mod aux_path_tests {
    use super::*;
    use std::path::PathBuf;

    // An escape by two levels never folds back inside.
    #[test]
    fn each_climb_above_the_start_is_kept() {
        let cases = [
            ("../../x", "../../x"),
            ("web/../../../x.json", "../../x.json"),
            ("a/./b/../c", "a/c"),
            ("/a/../../x", "/x"),
        ];
        for (path, normal) in cases {
            assert_eq!(
                normalize_lexical(Path::new(path)),
                PathBuf::from(normal),
                "{path}"
            );
        }
    }

    #[test]
    fn exact_config_basename_is_config_file() {
        // Issue #6218: VitePress auto-discovers `<locale>/config.ts` (and the
        // root `config.ts`) by filesystem convention; no static `import` points
        // to them, so their `export default` is not a dead export.
        assert!(is_config_file(&PathBuf::from("docs/ja/config.ts")));
        assert!(is_config_file(&PathBuf::from("docs/config.ts")));
        assert!(is_config_file(&PathBuf::from("config.js")));
        assert!(is_config_file(&PathBuf::from("config.mts")));
        assert!(is_config_file(&PathBuf::from("config.mjs")));
        assert!(is_config_file(&PathBuf::from("config.cjs")));
        assert!(is_config_file(&PathBuf::from("config.cts")));
        // `*.config.*` is already covered by the stem branch.
        assert!(is_config_file(&PathBuf::from("app.config.ts")));
        // Negative controls: base name is not exactly `config.<ext>`, so a dead
        // export in these files must still be flagged.
        assert!(!is_config_file(&PathBuf::from("src/configHelpers.ts")));
        assert!(!is_config_file(&PathBuf::from("src/config-utils.ts")));
        assert!(!is_config_file(&PathBuf::from("src/userconfig.ts")));
    }

    #[test]
    fn aux_dir_segments_match() {
        for dir in [
            "scripts",
            "bin",
            "config",
            "migrations",
            "samples",
            "samples-dev",
            "examples",
            "example-apps",
            "playground",
            "playgrounds",
            "devtools",
            "templates",
            "template",
            "scaffold",
            "boilerplate",
            "benchmarks",
            "bench",
            "perf",
            "perf-testing",
            "performance",
            "performance-tests",
            "__performance_tests__",
        ] {
            assert!(
                is_aux_dir_path(&PathBuf::from(format!("pkg/{dir}/file.ts"))),
                "{dir}/ should be an aux dir"
            );
        }
        // Segment (not substring) match — guards no-extraneous-import's
        // still_flags_dev_dep_outside_config_dir / _sample_dirs tests.
        assert!(!is_aux_dir_path(&PathBuf::from("src/appconfig/index.ts")));
        assert!(!is_aux_dir_path(&PathBuf::from("src/mysamples/index.ts")));
        assert!(!is_aux_dir_path(&PathBuf::from("src/templated/index.ts")));
        assert!(!is_aux_dir_path(&PathBuf::from("src/mydevtools/index.ts")));
        assert!(!is_aux_dir_path(&PathBuf::from("src/app/login.ts")));
    }

    #[test]
    fn cargo_example_path_matches_examples_and_disabled_variants() {
        assert!(is_cargo_example_path(&PathBuf::from(
            "examples/search-stdin.rs"
        )));
        assert!(is_cargo_example_path(&PathBuf::from(
            "crates/foo/examples/demo.rs"
        )));
        // #4779: disabled-example variants delimited by `_`.
        assert!(is_cargo_example_path(&PathBuf::from(
            "examples_disabled/migration/src/main.rs"
        )));
        assert!(is_cargo_example_path(&PathBuf::from(
            "examples_old/demo.rs"
        )));
        assert!(is_cargo_example_path(&PathBuf::from(
            "disabled_examples/demo.rs"
        )));
        // Token (not substring) match — an unrelated source file stays checked.
        assert!(!is_cargo_example_path(&PathBuf::from(
            "src/examplesHelper.rs"
        )));
        assert!(!is_cargo_example_path(&PathBuf::from("src/lib.rs")));
    }

    #[test]
    fn developer_script_path_is_narrow() {
        assert!(is_developer_script_path(&PathBuf::from(
            "scripts/import-legacy-data.ts"
        )));
        assert!(is_developer_script_path(&PathBuf::from("pkg/bin/cli.ts")));
        assert!(is_developer_script_path(&PathBuf::from(
            "db/migrations/0001.ts"
        )));
        // The narrow predicate must NOT cover config/examples/templates.
        assert!(!is_developer_script_path(&PathBuf::from(
            "config/helpers.ts"
        )));
        assert!(!is_developer_script_path(&PathBuf::from(
            "examples/app/page.tsx"
        )));
        assert!(!is_developer_script_path(&PathBuf::from(
            "templates/app/page.tsx"
        )));
    }

    #[test]
    fn top_level_script_dir_is_root_anchored() {
        let root = PathBuf::from("/repo");
        for dir in [
            "scripts",
            "bin",
            "tools",
            "examples",
            "example-apps",
            "benchmark",
            "benchmarks",
        ] {
            assert!(
                is_top_level_script_dir_path(&root.join(format!("{dir}/run.ts")), &root),
                "top-level {dir}/ is a CLI/automation entry dir"
            );
        }
        // Issue #1657: an inline build script under top-level `scripts/`.
        assert!(is_top_level_script_dir_path(
            &root.join("scripts/precompile.mjs"),
            &root
        ));
        // Anchored at the root only: a nested `src/scripts/` library helper is
        // a real importable module and must NOT be exempted.
        assert!(!is_top_level_script_dir_path(
            &root.join("src/scripts/util.ts"),
            &root
        ));
        assert!(!is_top_level_script_dir_path(
            &root.join("src/app/login.ts"),
            &root
        ));
    }

    #[test]
    fn top_level_resources_dir_is_root_anchored() {
        // Issue #2399: a top-level `resources/` directory holds build tooling.
        let root = PathBuf::from("/repo");
        assert!(is_top_level_resources_dir_path(
            &root.join("resources/build-npm.ts"),
            &root
        ));
        assert!(is_top_level_resources_dir_path(
            &root.join("resources/benchmark/worker-timing.js"),
            &root
        ));
        // Anchored at the root only: a nested `src/resources/` is runtime code.
        assert!(!is_top_level_resources_dir_path(
            &root.join("src/resources/loader.ts"),
            &root
        ));
        // A segment merely containing "resources" must not match.
        assert!(!is_top_level_resources_dir_path(
            &root.join("resourcesLoader/x.ts"),
            &root
        ));
    }

    #[test]
    fn nuxt_auto_imported_file_matches_composables_and_utils() {
        // Issue #4482: Nitro auto-imports every export under `server/utils/`.
        assert!(is_nuxt_auto_imported_file(Path::new(
            "playground/server/utils/session.ts"
        )));
        // Composables exemption (client-side auto-import).
        assert!(is_nuxt_auto_imported_file(Path::new(
            "composables/useFoo.ts"
        )));
        // Issue #4673: Nuxt auto-imports every named export under `utils/` —
        // both Nuxt 3's root `utils/` and Nuxt 4's `app/utils/`.
        assert!(is_nuxt_auto_imported_file(Path::new("utils/helpers.ts")));
        assert!(is_nuxt_auto_imported_file(Path::new("app/utils/url.ts")));
        // A `server/` segment without a following `utils/` is not auto-imported.
        assert!(!is_nuxt_auto_imported_file(Path::new(
            "src/server/handler.ts"
        )));
    }

    #[test]
    fn quasar_ssr_entry_file_matches_src_ssr_server_only() {
        // Issue #4711: the Quasar CLI reads `src-ssr/server.{js,ts}` named exports.
        assert!(is_quasar_ssr_entry_file(Path::new("src-ssr/server.js")));
        assert!(is_quasar_ssr_entry_file(Path::new(
            "ui/playground/src-ssr/server.ts"
        )));
        assert!(is_quasar_ssr_entry_file(Path::new("src-ssr/server.mjs")));
        // A `server.*` outside `src-ssr/` is an ordinary module.
        assert!(!is_quasar_ssr_entry_file(Path::new("src/server.ts")));
        // Other files inside `src-ssr/` are not the convention entry point.
        assert!(!is_quasar_ssr_entry_file(Path::new(
            "src-ssr/middlewares/render.ts"
        )));
        assert!(!is_quasar_ssr_entry_file(Path::new(
            "src-ssr/server-config.ts"
        )));
    }

    #[test]
    fn nuxt_mcp_toolkit_file_matches_server_mcp_convention_dirs() {
        // Issue #5121: `@nuxtjs/mcp-toolkit` auto-discovers modules under
        // `server/mcp/{tools,resources,prompts}/`.
        assert!(is_nuxt_mcp_toolkit_file(Path::new(
            "docs/server/mcp/tools/get-component.ts"
        )));
        assert!(is_nuxt_mcp_toolkit_file(Path::new(
            "server/mcp/resources/components.ts"
        )));
        assert!(is_nuxt_mcp_toolkit_file(Path::new(
            "server/mcp/prompts/find-component-for-usecase.ts"
        )));
        // A `mcp/` directory not directly under `server/` is not the convention.
        assert!(!is_nuxt_mcp_toolkit_file(Path::new("src/mcp/tools/x.ts")));
        // A `server/mcp/` subdir other than the three kinds is not exempt.
        assert!(!is_nuxt_mcp_toolkit_file(Path::new(
            "server/mcp/utils/registry.ts"
        )));
        // A `server/` file without the `mcp/tools` layout stays subject to the rule.
        assert!(!is_nuxt_mcp_toolkit_file(Path::new("server/api/tools.ts")));
    }

    #[test]
    fn build_script_and_sample_dir_segments() {
        let root = PathBuf::from("/repo");
        assert!(is_build_script_path(&root.join("scripts/gen.ts"), &root));
        assert!(is_build_script_path(&root.join("config/helpers.ts"), &root));
        assert!(!is_build_script_path(
            &root.join("src/appconfig/index.ts"),
            &root
        ));
        // Root-level build/bundle scripts are tooling, exempt at the root only.
        assert!(is_build_script_path(&root.join("build.ts"), &root));
        assert!(is_build_script_path(&root.join("bundle.mjs"), &root));
        assert!(!is_build_script_path(&root.join("src/build.ts"), &root));
        assert!(!is_build_script_path(&root.join("app.ts"), &root));
        assert!(is_sample_dir_path(&PathBuf::from("samples-dev/x.ts")));
        assert!(is_sample_dir_path(&PathBuf::from("examples/app.ts")));
        // Issue #1563: component-library demo/example directories.
        assert!(is_sample_dir_path(&PathBuf::from(
            "components/tabs/demo/style-class.tsx"
        )));
        assert!(is_sample_dir_path(&PathBuf::from(
            "packages/foo/demos/index.tsx"
        )));
        assert!(is_sample_dir_path(&PathBuf::from("example/app.ts")));
        // Issue #1214: singular `sample/` directory.
        assert!(is_sample_dir_path(&PathBuf::from(
            "packages/foo/sample/usage.ts"
        )));
        assert!(!is_sample_dir_path(&PathBuf::from(
            "src/mysamples/index.ts"
        )));
        // Segment (not substring) match — `myexamples` must not match `examples`.
        assert!(!is_sample_dir_path(&PathBuf::from("src/myexamples/foo.ts")));
        // Segment (not substring) match — `demonstration` must not match `demo`.
        assert!(!is_sample_dir_path(&PathBuf::from(
            "src/demonstration/index.ts"
        )));
    }

    #[test]
    fn type_test_file_covers_tsd_conventions_issue3324() {
        // The issue's exact reproducer paths.
        assert!(is_type_test_file(&PathBuf::from("test-d/jsonify.ts")));
        assert!(is_type_test_file(&PathBuf::from(
            "test-d/conditional-simplify.ts"
        )));
        assert!(is_type_test_file(&PathBuf::from(
            "test-d/structured-cloneable.ts"
        )));
        // Other tsd/dtslint directory and filename conventions.
        assert!(is_type_test_file(&PathBuf::from("src/test-d/types.ts")));
        assert!(is_type_test_file(&PathBuf::from("test-tsd/common.ts")));
        assert!(is_type_test_file(&PathBuf::from("dtslint/Array.ts")));
        assert!(is_type_test_file(&PathBuf::from("spec-dtslint/index.d.ts")));
        assert!(is_type_test_file(&PathBuf::from("__tests_dts__/config.ts")));
        assert!(is_type_test_file(&PathBuf::from("src/schema.test-d.ts")));
        assert!(is_type_test_file(&PathBuf::from("src/addDays/test.tp.ts")));
        assert!(is_type_test_file(&PathBuf::from("src/and.types-test.ts")));
        assert!(is_type_test_file(&PathBuf::from("src/and.types-test.tsx")));
        // Narrower than `in_test_dir`: ordinary unit-test files are NOT type
        // tests, so the wrapper-/`Function`-type bans still apply to them.
        assert!(!is_type_test_file(&PathBuf::from("src/widget.test.ts")));
        assert!(!is_type_test_file(&PathBuf::from("src/widget.spec.ts")));
        assert!(!is_type_test_file(&PathBuf::from("__tests__/widget.ts")));
        assert!(!is_type_test_file(&PathBuf::from("src/widget.ts")));
        // Segment (not substring) match — `test-data/` is not a type-test dir.
        assert!(!is_type_test_file(&PathBuf::from("test-data/widget.ts")));
    }

    #[test]
    fn type_compilation_test_path_covers_typecheck_convention_issue4940() {
        // Issue #4940: vue-virtual-scroller's `.typecheck.ts` infix and
        // `typecheck/` directory are type-compilation-test files.
        assert!(is_type_compilation_test_path(&PathBuf::from(
            "packages/vue-virtual-scroller/src/typecheck/generic-composables.typecheck.ts"
        )));
        assert!(is_type_compilation_test_path(&PathBuf::from(
            "src/typecheck/index.ts"
        )));
        assert!(is_type_compilation_test_path(&PathBuf::from(
            "src/generic-composables.typecheck.ts"
        )));
        // Pre-existing type-compilation-test directory conventions still match.
        assert!(is_type_compilation_test_path(&PathBuf::from(
            "tsc-build/index.ts"
        )));
        assert!(is_type_compilation_test_path(&PathBuf::from(
            "type-tests/api.ts"
        )));
        // Segment (not substring) match — an unrelated `type-checker/` dir or a
        // `typecheck` token embedded in a longer name must NOT match.
        assert!(!is_type_compilation_test_path(&PathBuf::from(
            "src/type-checker/run.ts"
        )));
        assert!(!is_type_compilation_test_path(&PathBuf::from(
            "src/typecheckers/run.ts"
        )));
        assert!(!is_type_compilation_test_path(&PathBuf::from(
            "src/widget.ts"
        )));
        // The infix requires surrounding dots — a bare `typecheck.ts` filename
        // (no leading dot, e.g. a `typecheck` runtime module) does NOT match.
        assert!(!is_type_compilation_test_path(&PathBuf::from(
            "src/typecheck.ts"
        )));
    }

    #[test]
    fn type_compilation_test_path_covers_test_dts_convention_issue5053() {
        // Issue #5053: vue/test-utils's `test-dts/` directory and `.d-test.ts`
        // infix are type-compilation-test files (compile-time `expectType`/
        // `expectError` assertions, never run at runtime).
        assert!(is_type_compilation_test_path(&PathBuf::from(
            "test-dts/shallowMount.d-test.ts"
        )));
        assert!(is_type_compilation_test_path(&PathBuf::from(
            "packages/test-utils/test-dts/mount.d-test.ts"
        )));
        // The `.d-test.` infix matches even outside a `test-dts/` directory.
        assert!(is_type_compilation_test_path(&PathBuf::from(
            "src/shallowMount.d-test.ts"
        )));
        // Segment (not substring) match — an unrelated `test-dts-helpers/` dir
        // must NOT match.
        assert!(!is_type_compilation_test_path(&PathBuf::from(
            "src/test-dts-helpers/run.ts"
        )));
        // The infix requires surrounding dots — a bare `d-test.ts` filename
        // (no leading dot) does NOT match.
        assert!(!is_type_compilation_test_path(&PathBuf::from(
            "src/d-test.ts"
        )));
        assert!(!is_type_compilation_test_path(&PathBuf::from(
            "src/myd-test.ts"
        )));
    }

    #[test]
    fn type_compilation_test_path_covers_file_stem_convention_issue5368() {
        // Issue #5368: KeystoneJS names a compile-time type-assertion suite by the
        // file stem (`src/types/type-tests.ts`), not a parent directory. The stem
        // must equal a curated plural type-test name exactly.
        assert!(is_type_compilation_test_path(&PathBuf::from(
            "packages/core/src/types/type-tests.ts"
        )));
        assert!(is_type_compilation_test_path(&PathBuf::from(
            "src/types-tests.ts"
        )));
        // Stem match (not substring) — a runtime test file whose stem merely ends
        // in `-tests` (e.g. `widget-tests.ts`) is NOT a type-compilation test.
        assert!(!is_type_compilation_test_path(&PathBuf::from(
            "src/widget-tests.ts"
        )));
        assert!(!is_type_compilation_test_path(&PathBuf::from(
            "src/type-tests-helpers.ts"
        )));
        assert!(!is_type_compilation_test_path(&PathBuf::from(
            "src/utils.ts"
        )));
        // Bare `typecheck`/`type-check` stems can name a runtime module, so they
        // stay non-matching at the file-stem level (issue #4940 invariant).
        assert!(!is_type_compilation_test_path(&PathBuf::from(
            "src/typecheck.ts"
        )));
        assert!(!is_type_compilation_test_path(&PathBuf::from(
            "src/type-check.ts"
        )));
    }

    #[test]
    fn scaffold_template_path_is_narrow() {
        // Scaffold template dirs (issue #1753): create-t3-app layout.
        assert!(is_scaffold_template_path(&PathBuf::from(
            "cli/template/extras/src/app/page/base.tsx"
        )));
        assert!(is_scaffold_template_path(&PathBuf::from(
            "templates/app/page.tsx"
        )));
        assert!(is_scaffold_template_path(&PathBuf::from(
            "scaffold/index.ts"
        )));
        assert!(is_scaffold_template_path(&PathBuf::from(
            "boilerplate/main.ts"
        )));
        // Narrower than is_aux_dir_path: these must NOT be skipped — an
        // unresolved relative import in config/scripts/migrations/examples is a
        // real error.
        assert!(!is_scaffold_template_path(&PathBuf::from(
            "config/next.config.js"
        )));
        assert!(!is_scaffold_template_path(&PathBuf::from("scripts/gen.ts")));
        assert!(!is_scaffold_template_path(&PathBuf::from(
            "examples/app/page.tsx"
        )));
        // Segment (not substring) match.
        assert!(!is_scaffold_template_path(&PathBuf::from(
            "src/templated/index.ts"
        )));
        assert!(!is_scaffold_template_path(&PathBuf::from(
            "src/app/login.ts"
        )));
    }

    #[test]
    fn auto_mock_dir_path_segments() {
        // Issue #1755: Jest/Vitest `__mocks__/` manual-mock convention.
        assert!(is_auto_mock_dir_path(&PathBuf::from(
            "apps/react-vite/__mocks__/zustand.ts"
        )));
        assert!(is_auto_mock_dir_path(&PathBuf::from("__mocks__/fs.js")));
        // Segment (not substring) match.
        assert!(!is_auto_mock_dir_path(&PathBuf::from(
            "src/my__mocks__data/index.ts"
        )));
        assert!(!is_auto_mock_dir_path(&PathBuf::from("src/app/login.ts")));
    }

    #[test]
    fn mock_or_fixture_dir_path_segments() {
        // Issue #1591: mock config-flag and fixture constants under a
        // mock/fixture directory.
        assert!(is_mock_or_fixture_dir_path(&PathBuf::from(
            "test/mocks/nuxt-config.ts"
        )));
        assert!(is_mock_or_fixture_dir_path(&PathBuf::from(
            "src/mock/config.ts"
        )));
        assert!(is_mock_or_fixture_dir_path(&PathBuf::from(
            "__mocks__/fs.js"
        )));
        assert!(is_mock_or_fixture_dir_path(&PathBuf::from(
            "test/fixtures/data.ts"
        )));
        assert!(is_mock_or_fixture_dir_path(&PathBuf::from(
            "__fixtures__/sample.ts"
        )));
        // Issue #2115: jscodeshift `__testfixtures__/` codemod fixture dir.
        assert!(is_mock_or_fixture_dir_path(&PathBuf::from(
            "src/v5/rename-properties/__testfixtures__/rename-cache-time.input.tsx"
        )));
        // Issue #1315: syntax-highlighter `syntax-tests/` fixture dir.
        assert!(is_mock_or_fixture_dir_path(&PathBuf::from(
            "tests/syntax-tests/source/TypeScript/example.ts"
        )));
        // Segment (not substring) match.
        assert!(!is_mock_or_fixture_dir_path(&PathBuf::from(
            "src/mockingbird/index.ts"
        )));
        assert!(!is_mock_or_fixture_dir_path(&PathBuf::from(
            "src/fixturesHelper.ts"
        )));
        assert!(!is_mock_or_fixture_dir_path(&PathBuf::from(
            "src/__testfixtures__data/index.ts"
        )));
        assert!(!is_mock_or_fixture_dir_path(&PathBuf::from(
            "syntax-tests-data/foo.ts"
        )));
        assert!(!is_mock_or_fixture_dir_path(&PathBuf::from(
            "src/app/login.ts"
        )));
    }

    #[test]
    fn test_scaffolding_path_covers_dirs_and_infixes() {
        // A test-suite directory segment, at the root or nested.
        assert!(is_test_scaffolding_path(&PathBuf::from(
            "test/plots/shorthand-tickX.ts"
        )));
        assert!(is_test_scaffolding_path(&PathBuf::from(
            "packages/foo/tests/io.ts"
        )));
        assert!(is_test_scaffolding_path(&PathBuf::from(
            "__tests__/Router-test.tsx"
        )));
        assert!(is_test_scaffolding_path(&PathBuf::from(
            "packages/tests/server/regression/issue-3351-TRPCError.test.ts"
        )));
        // A mock/fixture directory segment, via the shared classifier.
        assert!(is_test_scaffolding_path(&PathBuf::from(
            "__fixtures__/render-My.ts"
        )));
        assert!(is_test_scaffolding_path(&PathBuf::from(
            "src/__mocks__/server.ts"
        )));
        // A `.test.`/`.spec.` infix on a file co-located in production source.
        assert!(is_test_scaffolding_path(&PathBuf::from(
            "src/plots/shorthand-tickX.test.ts"
        )));
        assert!(is_test_scaffolding_path(&PathBuf::from(
            "src/plots/aspect.spec.ts"
        )));
        // Segment (not substring) match — `contest/`, `latest/` and a stem
        // merely containing `test` are production source.
        assert!(!is_test_scaffolding_path(&PathBuf::from(
            "src/contest/shorthand-tickX.ts"
        )));
        assert!(!is_test_scaffolding_path(&PathBuf::from(
            "src/latest/index.ts"
        )));
        assert!(!is_test_scaffolding_path(&PathBuf::from(
            "src/testHarness.ts"
        )));
        assert!(!is_test_scaffolding_path(&PathBuf::from(
            "src/app/login.ts"
        )));
    }

    #[test]
    fn numeric_ordering_prefix_strips_sort_key_only() {
        // Every separator, in the ordered-directory and docs-example shapes.
        assert_eq!(
            strip_numeric_ordering_prefix("01.auth.global.ts"),
            Some("auth.global.ts")
        );
        assert_eq!(
            strip_numeric_ordering_prefix("0065_comment_newline.rs"),
            Some("comment_newline.rs")
        );
        assert_eq!(
            strip_numeric_ordering_prefix("0010-single-row.js"),
            Some("single-row.js")
        );
        // No digits, no separator after the digits, and nothing after the
        // separator are all "not an ordering prefix".
        assert!(strip_numeric_ordering_prefix("auth.ts").is_none());
        assert!(strip_numeric_ordering_prefix("01auth.ts").is_none());
        assert!(strip_numeric_ordering_prefix("01.").is_none());
        // A purely numeric stem is a name, not a prefix: the `.` there is the
        // extension separator, so nothing is stripped.
        assert!(strip_numeric_ordering_prefix("404.js").is_none());
        assert!(strip_numeric_ordering_prefix("0010.js").is_none());
        // Only the leading numeric segment is a prefix — a timestamp keeps the
        // rest of its digits.
        assert_eq!(
            strip_numeric_ordering_prefix("2021_09_18_create_user.ts"),
            Some("09_18_create_user.ts")
        );
    }

    #[test]
    fn test_infra_dir_path_segments() {
        // Issue #1756: the `testing/` test-infrastructure convention.
        assert!(is_test_infra_dir_path(&PathBuf::from(
            "apps/react-vite/src/testing/mocks/utils.ts"
        )));
        assert!(is_test_infra_dir_path(&PathBuf::from(
            "apps/react-vite/src/testing/setup-tests.ts"
        )));
        // Segment (not substring) match.
        assert!(!is_test_infra_dir_path(&PathBuf::from(
            "src/testingLibraryWrapper.ts"
        )));
        assert!(!is_test_infra_dir_path(&PathBuf::from("src/app/login.ts")));
    }

    #[test]
    fn nuxt_server_route_file_segments() {
        // Issue #4494: Nitro consumes `server/middleware/` default exports by
        // path, the same convention as `server/api/`/`server/routes/`.
        assert!(is_nuxt_server_route_file(Path::new(
            "playground/server/middleware/auth.ts"
        )));
        assert!(is_nuxt_server_route_file(Path::new("server/api/users.ts")));
        assert!(is_nuxt_server_route_file(Path::new(
            "server/routes/health.ts"
        )));
        // `middleware/` alone (Nuxt route middleware, not under `server/`) is not
        // a Nitro server module and stays subject to the rule.
        assert!(!is_nuxt_server_route_file(Path::new("middleware/auth.ts")));
        // `server/` followed by an unrelated segment is not a Nitro route module.
        assert!(!is_nuxt_server_route_file(Path::new(
            "src/server/handler.ts"
        )));
    }

    #[test]
    fn nuxt_server_dir_file_segments() {
        // Issue #5108: any file under a `server/` segment is server-only Nitro/H3
        // code, broader than the file-system-routed subdirectories.
        assert!(is_nuxt_server_dir_file(Path::new(
            "src/runtime/server/api.ts"
        )));
        assert!(is_nuxt_server_dir_file(Path::new("server/api/icon.ts")));
        assert!(is_nuxt_server_dir_file(Path::new("server/plugins/db.ts")));
        assert!(is_nuxt_server_dir_file(Path::new("src/server/handler.ts")));
        // No `server/` segment — application/composable code stays subject.
        assert!(!is_nuxt_server_dir_file(Path::new(
            "composables/useToken.ts"
        )));
        // Segment (not substring) match.
        assert!(!is_nuxt_server_dir_file(Path::new("src/myserver.ts")));
        assert!(!is_nuxt_server_dir_file(Path::new("src/serverless/fn.ts")));
    }

    #[test]
    fn nuxt_client_only_file_infix() {
        // Issue #5105: Nuxt strips `*.client.*` files from the SSR bundle, so
        // they run only in the browser and browser globals are safe there.
        assert!(is_nuxt_client_only_file(Path::new(
            "src/runtime/plugin.client.ts"
        )));
        assert!(is_nuxt_client_only_file(Path::new("plugins/foo.client.ts")));
        assert!(is_nuxt_client_only_file(Path::new(
            "plugins/sentry.client.js"
        )));
        assert!(is_nuxt_client_only_file(Path::new(
            "components/Map.client.vue"
        )));
        // A bare `client.{ts,js}` module is itself the client-only entry.
        assert!(is_nuxt_client_only_file(Path::new("plugins/client.ts")));
        // No `.client.` infix — universal files run during SSR and stay subject.
        assert!(!is_nuxt_client_only_file(Path::new("plugins/foo.ts")));
        assert!(!is_nuxt_client_only_file(Path::new(
            "components/Map.server.vue"
        )));
        // `client` as a directory or a name fragment must not match.
        assert!(!is_nuxt_client_only_file(Path::new("client/index.ts")));
        assert!(!is_nuxt_client_only_file(Path::new("src/myclient.ts")));
    }

    #[test]
    fn nuxt_plugin_file_segments() {
        // Issue #4820: Nuxt auto-loads files directly in `plugins/` (Nuxt 3) or
        // `app/plugins/` (Nuxt 4) and calls their `export default
        // defineNuxtPlugin(...)` by directory convention.
        assert!(is_nuxt_plugin_file(Path::new("plugins/wagmi.ts")));
        assert!(is_nuxt_plugin_file(Path::new("app/plugins/wagmi.ts")));
        assert!(is_nuxt_plugin_file(Path::new(
            "playgrounds/nuxt/plugins/wagmi.ts"
        )));
        // A nested helper under `plugins/` is not itself a registered plugin.
        assert!(!is_nuxt_plugin_file(Path::new("plugins/utils/format.ts")));
        // An unrelated directory whose name merely contains `plugins` does not
        // qualify; only the exact `plugins/` parent segment matches.
        assert!(!is_nuxt_plugin_file(Path::new("src/myplugins/wagmi.ts")));
    }

    #[test]
    fn nuxt_app_middleware_file_segments() {
        // Issue #6831: Nuxt auto-discovers app route middleware under
        // `middleware/` (or `<layer>/middleware/`) and calls its `export default
        // defineNuxtRouteMiddleware(...)` by route convention.
        assert!(is_nuxt_app_middleware_file(Path::new(
            "apps/volt/middleware/route.global.ts"
        )));
        assert!(is_nuxt_app_middleware_file(Path::new("middleware/auth.ts")));
        // `server/middleware/` is Nitro server middleware, covered by
        // `is_nuxt_server_route_file`, not the app-router path.
        assert!(!is_nuxt_app_middleware_file(Path::new(
            "server/middleware/auth.ts"
        )));
        assert!(!is_nuxt_app_middleware_file(Path::new(
            "src/server/middleware/auth.ts"
        )));
        // No `middleware/` segment — application code stays subject to the rule.
        assert!(!is_nuxt_app_middleware_file(Path::new(
            "composables/useToken.ts"
        )));
    }

    #[test]
    fn vite_fake_server_mock_file_segments() {
        // Issue #4798: `vite-plugin-fake-server` glob-discovers every file under
        // its `include` directory (`mock/`/`mocks/`) and consumes the `export
        // default defineFakeRoute(...)` by directory convention.
        assert!(is_vite_fake_server_mock_file(Path::new("mock/login.ts")));
        assert!(is_vite_fake_server_mock_file(Path::new("mocks/user.ts")));
        // The plugin scans the whole subtree, so nested mock files qualify too.
        assert!(is_vite_fake_server_mock_file(Path::new(
            "mock/system/user.ts"
        )));
        assert!(is_vite_fake_server_mock_file(Path::new(
            "src/mock/login.ts"
        )));
        // A directory whose name merely contains `mock` does not qualify; only
        // the exact `mock`/`mocks` path segment matches.
        assert!(!is_vite_fake_server_mock_file(Path::new(
            "src/mockups/login.ts"
        )));
        assert!(!is_vite_fake_server_mock_file(Path::new(
            "src/api/login.ts"
        )));
    }

    #[test]
    fn fuzz_targets_path_match() {
        assert!(is_fuzz_targets_path(&PathBuf::from(
            "fuzz/fuzz_targets/parse.rs"
        )));
        assert!(!is_fuzz_targets_path(&PathBuf::from("src/lib.rs")));
    }

    #[test]
    fn fuzz_harness_path_match_issue_8120() {
        // Issue #8120: the harness convention is the `fuzz/` crate directory, not
        // cargo-fuzz's `fuzz_targets/` segment alone — chessops' JS targets live
        // at `fuzz/src/*.fuzz.ts`, AFL's at `fuzz-afl/fuzzers/`.
        assert!(is_fuzz_harness_path(&PathBuf::from("fuzz/src/uci.fuzz.ts")));
        assert!(is_fuzz_harness_path(&PathBuf::from(
            "fuzz/fuzz_targets/parse.rs"
        )));
        assert!(is_fuzz_harness_path(&PathBuf::from(
            "fuzz-afl/fuzzers/a.rs"
        )));
        assert!(is_fuzz_harness_path(&PathBuf::from("fuzzing/target.js")));
        assert!(!is_fuzz_harness_path(&PathBuf::from("src/lib.rs")));
        // Segment equality, not prefix: a `fuzzy/` directory is unrelated.
        assert!(!is_fuzz_harness_path(&PathBuf::from("fuzzy/match.ts")));
    }

    #[test]
    fn test_suite_factory_suffix_match() {
        // Issue #1661: PascalCase `Tests`/`Spec` test-suite-factory convention.
        assert!(has_test_suite_factory_suffix(&PathBuf::from(
            "packages/integration-testsuite/src/apolloServerTests.ts"
        )));
        assert!(has_test_suite_factory_suffix(&PathBuf::from(
            "src/httpServerTests.js"
        )));
        assert!(has_test_suite_factory_suffix(&PathBuf::from(
            "src/queryTests.tsx"
        )));
        assert!(has_test_suite_factory_suffix(&PathBuf::from(
            "src/parserSpec.ts"
        )));
        // Negative space: ordinary words that merely end in lowercase `tests`/`spec`
        // (no capital boundary) are production files, not test factories.
        assert!(!has_test_suite_factory_suffix(&PathBuf::from(
            "src/manifests.ts"
        )));
        assert!(!has_test_suite_factory_suffix(&PathBuf::from(
            "src/respec.ts"
        )));
        // The suffix must be a camelCase word boundary, not the whole stem.
        assert!(!has_test_suite_factory_suffix(&PathBuf::from(
            "src/Tests.ts"
        )));
        assert!(!has_test_suite_factory_suffix(&PathBuf::from(
            "src/Spec.ts"
        )));
        // Only JS/TS source extensions qualify.
        assert!(!has_test_suite_factory_suffix(&PathBuf::from(
            "src/apolloServerTests.md"
        )));
    }

    #[test]
    fn extraneous_test_file_union() {
        assert!(is_extraneous_test_file(&PathBuf::from(
            "src/login-form.test.tsx"
        )));
        assert!(is_extraneous_test_file(&PathBuf::from("src/foo.spec.ts")));
        assert!(is_extraneous_test_file(&PathBuf::from(
            "src/__testUtils__/expectJSON.ts"
        )));
        assert!(is_extraneous_test_file(&PathBuf::from(
            "src/endOfWeek/test.ts"
        )));
        assert!(is_extraneous_test_file(&PathBuf::from(
            "src/startOfWeek/spec.ts"
        )));
        // Issue #1915: date-fns `.tp.` type-probe convention.
        assert!(is_extraneous_test_file(&PathBuf::from(
            "src/addBusinessDays/test.tp.ts"
        )));
        // Issue #1891: root-level test-runner tooling named with a framework prefix.
        assert!(is_extraneous_test_file(&PathBuf::from(
            "vitest-custom-reporter.ts"
        )));
        assert!(is_extraneous_test_file(&PathBuf::from("jest-setup.ts")));
        // Issue #2118: package-root global setup files named by the setup-file
        // convention (no test directory, no `.setup.` infix).
        assert!(is_extraneous_test_file(&PathBuf::from(
            "packages/react-query/test-setup.ts"
        )));
        assert!(is_extraneous_test_file(&PathBuf::from("test-setup.mts")));
        assert!(is_extraneous_test_file(&PathBuf::from("setup-tests.js")));
        assert!(is_extraneous_test_file(&PathBuf::from("setupTests.ts")));
        // Issue #4736: test infrastructure housed under a `vitest/` directory
        // (setup files, custom environments) is loaded only by the test runner.
        assert!(is_extraneous_test_file(&PathBuf::from(
            "packages/plugins/ui-theme/vitest/setup.ts"
        )));
        assert!(!is_extraneous_test_file(&PathBuf::from("src/app/login.ts")));
        // Guard: `vitest` must be a `/vitest/` directory segment, not a substring
        // of an unrelated production file or directory name.
        assert!(!is_extraneous_test_file(&PathBuf::from(
            "src/vitestHelper.ts"
        )));
        // Guard: the prefix must be a real `vitest-`/`jest-` name boundary, not a
        // substring of an unrelated production file name.
        assert!(!is_extraneous_test_file(&PathBuf::from("src/jester.ts")));
        // Guard: a production file whose name merely contains "setup" as part of
        // a larger word must not match the setup-file convention.
        assert!(!is_extraneous_test_file(&PathBuf::from(
            "src/setupStore.ts"
        )));
    }

    #[test]
    fn storybook_story_infix_and_extension() {
        // Issue #1359: Storybook story files discovered via the glob loader.
        assert!(is_storybook_story(&PathBuf::from(
            "components/Button.stories.tsx"
        )));
        assert!(is_storybook_story(&PathBuf::from("src/Header.stories.ts")));
        assert!(is_storybook_story(&PathBuf::from("src/Card.stories.jsx")));
        assert!(is_storybook_story(&PathBuf::from("src/Card.stories.js")));
        assert!(is_storybook_story(&PathBuf::from("docs/Intro.stories.mdx")));
        // Older singular `.story.` convention.
        assert!(is_storybook_story(&PathBuf::from("src/Toggle.story.tsx")));
        // The extension gate keeps non-loaded sibling assets out.
        assert!(!is_storybook_story(&PathBuf::from(
            "src/Button.stories.css"
        )));
        assert!(!is_storybook_story(&PathBuf::from(
            "src/Button.stories.json"
        )));
        // An ordinary component file is not a story.
        assert!(!is_storybook_story(&PathBuf::from("src/Button.tsx")));
        // `stories`/`story` must be a `.`-delimited infix, not a stem substring.
        assert!(!is_storybook_story(&PathBuf::from("src/stories.ts")));
        assert!(!is_storybook_story(&PathBuf::from("src/storyboard.ts")));
    }

    #[test]
    fn storybook_config_dir_segment() {
        // Issue #6692: files under the `.storybook/` config directory.
        assert!(is_storybook_config_dir(&PathBuf::from(
            ".storybook/preview.ts"
        )));
        assert!(is_storybook_config_dir(&PathBuf::from(
            ".storybook/main.ts"
        )));
        assert!(is_storybook_config_dir(&PathBuf::from(
            "packages/ui/.storybook/manager.ts"
        )));
        // `.storybook` must be a directory segment, not a filename substring.
        assert!(!is_storybook_config_dir(&PathBuf::from(
            "src/storybook-helper.ts"
        )));
        assert!(!is_storybook_config_dir(&PathBuf::from("src/foo.ts")));
    }

    #[test]
    fn test_d_infix_filename() {
        assert!(has_test_d_infix(&PathBuf::from("src/Component.test-d.tsx")));
        assert!(has_test_d_infix(&PathBuf::from("schema.test-d.ts")));
        // A `test-d/` directory without the filename infix is NOT a filename
        // match (the directory branch lives in file_ctx::scan_path).
        assert!(!has_test_d_infix(&PathBuf::from("test-d/schema.ts")));
        assert!(!has_test_d_infix(&PathBuf::from("src/Component.tsx")));
    }

    #[test]
    fn type_probe_infix_filename() {
        // Issue #1915: date-fns `test.tp.ts` type-probe convention (stem
        // `test.tp`, so the `.tp.` infix is the marker, not the stem).
        assert!(has_type_probe_infix(&PathBuf::from(
            "src/addBusinessDays/test.tp.ts"
        )));
        assert!(has_type_probe_infix(&PathBuf::from(
            "src/addDays/foo.tp.tsx"
        )));
        // A plain co-located source file is not a type probe.
        assert!(!has_type_probe_infix(&PathBuf::from(
            "src/addDays/index.ts"
        )));
    }

    #[test]
    fn build_output_specifier_segments() {
        // Build artifacts (issue #1005) and codegen dirs (issue #1420).
        assert!(is_build_output_specifier("../../../dist/cjs/index.js"));
        assert!(is_build_output_specifier("../build/index.js"));
        assert!(is_build_output_specifier("./out/index.js"));
        assert!(is_build_output_specifier("./generated/prisma/client"));
        assert!(is_build_output_specifier("../src/__generated__/graphql"));
        assert!(is_build_output_specifier("./.prisma/client"));
        assert!(is_build_output_specifier("./prisma/client"));
        assert!(is_build_output_specifier("./gen/api"));
        assert!(is_build_output_specifier("./node_modules/@prisma/client"));
        // Segment match — substrings of another segment still flag.
        assert!(!is_build_output_specifier("./src/index.js"));
        assert!(!is_build_output_specifier("../distance/index.js"));
        assert!(!is_build_output_specifier("./distribution/x"));
        assert!(!is_build_output_specifier("./lib/util.js"));
        assert!(!is_build_output_specifier("./generated-things"));
        assert!(!is_build_output_specifier("./does-not-exist"));
    }

    #[test]
    fn framework_generated_route_types_specifier_segments() {
        // Issue #2221: React Router v7's code-generated `+types/` directory.
        assert!(is_framework_generated_route_types_specifier(
            "./+types/root.ts"
        ));
        assert!(is_framework_generated_route_types_specifier(
            "./+types/login.ts"
        ));
        assert!(is_framework_generated_route_types_specifier(
            "../+types/about"
        ));
        // Issue #3244: SvelteKit's code-generated `$types` module.
        assert!(is_framework_generated_route_types_specifier("./$types"));
        assert!(is_framework_generated_route_types_specifier(
            "../foo/$types"
        ));
        // Segment (not substring) match — a `+`/`$` elsewhere must not match.
        assert!(!is_framework_generated_route_types_specifier(
            "./my+types/x.ts"
        ));
        assert!(!is_framework_generated_route_types_specifier(
            "./types/root.ts"
        ));
        assert!(!is_framework_generated_route_types_specifier("./$typesfoo"));
        assert!(!is_framework_generated_route_types_specifier(
            "./does-not-exist.ts"
        ));
    }

    #[test]
    fn strip_specifier_query_drops_vite_directives() {
        // Issue #1582: Vite query-string asset imports — the `?…` directive is a
        // build-time transform, not part of the on-disk path.
        assert_eq!(strip_specifier_query("./file.txt?url"), "./file.txt");
        assert_eq!(strip_specifier_query("./image.png?raw"), "./image.png");
        assert_eq!(strip_specifier_query("./worker.js?worker"), "./worker.js");
        assert_eq!(strip_specifier_query("./data.csv?url&inline"), "./data.csv");
        assert_eq!(strip_specifier_query("../[url].txt?url"), "../[url].txt");
        assert_eq!(
            strip_specifier_query("/abs/styles.css?url"),
            "/abs/styles.css"
        );
        // A hash fragment is cut too; a query before a hash wins (URL grammar).
        assert_eq!(strip_specifier_query("./mod.js#frag"), "./mod.js");
        assert_eq!(strip_specifier_query("./mod.js?url#frag"), "./mod.js");
        // No suffix: returned unchanged.
        assert_eq!(strip_specifier_query("./file.txt"), "./file.txt");
        // Bare package specifiers are never on-disk paths here — left intact.
        assert_eq!(strip_specifier_query("react?weird"), "react?weird");
        assert_eq!(strip_specifier_query("@scope/pkg/sub"), "@scope/pkg/sub");
    }

    #[test]
    fn generated_file_specifier_suffixes() {
        assert!(is_generated_file_specifier("./routeTree.gen"));
        assert!(is_generated_file_specifier("./routeTree.gen.ts"));
        assert!(is_generated_file_specifier("../app/routeTree.gen"));
        assert!(is_generated_file_specifier(
            "../../runtime/client/idle.prebuilt.js"
        ));
        assert!(is_generated_file_specifier("./visible.prebuilt.js"));
        assert!(!is_generated_file_specifier("./routeTree"));
        assert!(!is_generated_file_specifier("./generated"));
        assert!(!is_generated_file_specifier("./idle.js"));
        assert!(!is_generated_file_specifier("./prebuilt"));
    }

    #[test]
    fn linter_spec_fixture_under_tests_specs() {
        // Issue #1438: rome-tools/Biome linter spec fixtures — valid/invalid
        // inputs and `.snap` outputs under a `tests/specs/` directory.
        assert!(is_linter_spec_fixture(&PathBuf::from(
            "crates/rome_js_analyze/tests/specs/a11y/noAccessKey/invalid.jsx"
        )));
        assert!(is_linter_spec_fixture(&PathBuf::from(
            "crates/rome_js_analyze/tests/specs/complexity/noUselessRename/invalid.js"
        )));
        assert!(is_linter_spec_fixture(&PathBuf::from(
            "crates/rome_js_analyze/tests/specs/a11y/useValidLang/valid.jsx"
        )));
        assert!(is_linter_spec_fixture(&PathBuf::from(
            "pkg/tests/specs/foo/valid.ts"
        )));
        // Snapshot outputs under the same dir.
        assert!(is_linter_spec_fixture(&PathBuf::from(
            "crates/rome_js_analyze/tests/specs/a11y/noAccessKey/invalid.jsx.snap"
        )));
        assert!(is_linter_spec_fixture(&PathBuf::from(
            "pkg/tests/specs/foo/invalid.snap.new"
        )));
        // `tests-`/`test-` prefixed test roots and singular `test/specs/`.
        assert!(is_linter_spec_fixture(&PathBuf::from(
            "pkg/test/specs/foo/valid.js"
        )));
        assert!(is_linter_spec_fixture(&PathBuf::from(
            "pkg/tests-integration/specs/foo/invalid.ts"
        )));
    }

    #[test]
    fn linter_spec_fixture_negative_space() {
        // A normal `src/valid.ts` with NO `tests/specs/` ancestor stays checked.
        assert!(!is_linter_spec_fixture(&PathBuf::from("src/valid.ts")));
        assert!(!is_linter_spec_fixture(&PathBuf::from("src/invalid.jsx")));
        // A `specs/` dir not under a test root is not a spec-fixture dir.
        assert!(!is_linter_spec_fixture(&PathBuf::from(
            "src/specs/valid.ts"
        )));
        // Under `tests/specs/`, only valid/invalid stems (or .snap) are fixtures;
        // a normal helper module there is still real test code.
        assert!(!is_linter_spec_fixture(&PathBuf::from(
            "crates/rome_js_analyze/tests/specs/utils/helper.ts"
        )));
        // Segment (not substring) match — `tests-specs/` is one segment, not
        // `tests/specs/`, and `myspecs/` is not `specs/`.
        assert!(!is_linter_spec_fixture(&PathBuf::from(
            "pkg/tests-specs/valid.ts"
        )));
        assert!(!is_linter_spec_fixture(&PathBuf::from(
            "pkg/tests/myspecs/valid.ts"
        )));
        // A `.snap` outside a spec dir is not exempted by this predicate.
        assert!(!is_linter_spec_fixture(&PathBuf::from(
            "src/__snapshots__/foo.snap"
        )));
    }

    #[test]
    fn rust_trybuild_fixture_covers_pass_fail_suites_issue3248() {
        // The issue's exact reproducer path (axum-macros).
        assert!(is_rust_trybuild_fixture(&PathBuf::from(
            "axum-macros/tests/from_ref/pass/reference-types.rs"
        )));
        // The `fail` half of the same convention.
        assert!(is_rust_trybuild_fixture(&PathBuf::from(
            "tests/x/fail/y.rs"
        )));
        // Anything nested under a pass/fail dir is a fixture.
        assert!(is_rust_trybuild_fixture(&PathBuf::from(
            "a/tests/x/pass/deep/nested/y.rs"
        )));
    }

    #[test]
    fn rust_trybuild_fixture_negative_space() {
        // A fixture directly under the suite, not under pass/fail, stays checked.
        assert!(!is_rust_trybuild_fixture(&PathBuf::from(
            "tests/from_ref/x.rs"
        )));
        // A `pass`/`fail` dir with no suite between it and `tests` is not the
        // trybuild convention.
        assert!(!is_rust_trybuild_fixture(&PathBuf::from("tests/pass/x.rs")));
        // A `pass`/`fail` dir not under `tests/` is unrelated source.
        assert!(!is_rust_trybuild_fixture(&PathBuf::from("src/pass/x.rs")));
    }

    #[test]
    fn rust_ui_test_fixture_covers_compiler_test_dirs_issue5153() {
        // The issue's exact reproducer path (proptest-derive).
        assert!(is_rust_ui_test_fixture(&PathBuf::from(
            "proptest-derive/tests/compile-fail/E0002-no-unions.rs"
        )));
        // The snake_case spelling of the same compiletest convention.
        assert!(is_rust_ui_test_fixture(&PathBuf::from(
            "tests/compile_fail/no-arbitrary.rs"
        )));
        // The existing `tests/ui/` rustc/trybuild convention still matches.
        assert!(is_rust_ui_test_fixture(&PathBuf::from(
            "tests/ui/untagged-struct.rs"
        )));
        // A `compile-fail` dir not under `tests/` is unrelated source.
        assert!(!is_rust_ui_test_fixture(&PathBuf::from(
            "src/compile-fail/x.rs"
        )));
        // A bare `ui` segment outside `tests/` stays checked.
        assert!(!is_rust_ui_test_fixture(&PathBuf::from("src/ui/widget.rs")));
    }

    #[test]
    fn cargo_bin_target_path_matches_src_bin_files_issue3230() {
        // The issue's exact reproducer path (clap).
        assert!(is_cargo_bin_target_path(&PathBuf::from(
            "src/bin/stdio-fixture.rs"
        )));
        // A workspace member's `src/bin/` is the same convention.
        assert!(is_cargo_bin_target_path(&PathBuf::from(
            "crates/foo/src/bin/my-tool.rs"
        )));
        // A file nested deeper under `src/bin/` is a module of a directory-based
        // binary and must still follow snake_case.
        assert!(!is_cargo_bin_target_path(&PathBuf::from(
            "src/bin/foo/my-helper.rs"
        )));
        // A `bin/` dir not directly under `src/` is unrelated.
        assert!(!is_cargo_bin_target_path(&PathBuf::from("bin/tool.rs")));
        // Ordinary library source is not a binary target.
        assert!(!is_cargo_bin_target_path(&PathBuf::from("src/lib.rs")));
    }

    #[test]
    fn cargo_bench_target_path_matches_benches_files_issue5179() {
        // The issue's exact reproducer path (nextest).
        assert!(is_cargo_bench_target_path(&PathBuf::from(
            "fixtures/fixture-project/benches/my-bench.rs"
        )));
        // A workspace member's `benches/` is the same convention.
        assert!(is_cargo_bench_target_path(&PathBuf::from(
            "crates/foo/benches/io.rs"
        )));
        // A file nested deeper under `benches/` is a module of a directory-based
        // benchmark and must still follow snake_case.
        assert!(!is_cargo_bench_target_path(&PathBuf::from(
            "benches/my_bench/my-helper.rs"
        )));
        // Ordinary library source is not a benchmark target.
        assert!(!is_cargo_bench_target_path(&PathBuf::from("src/lib.rs")));
    }

    #[test]
    fn cargo_integration_test_target_path_matches_tests_files_issue5193() {
        // The issue's exact reproducer path (indicatif).
        assert!(is_cargo_integration_test_target_path(&PathBuf::from(
            "tests/multi-autodrop.rs"
        )));
        // A workspace member's `tests/` is the same convention.
        assert!(is_cargo_integration_test_target_path(&PathBuf::from(
            "crates/foo/tests/io.rs"
        )));
        // A file nested deeper under `tests/` is a shared helper module and must
        // still follow snake_case.
        assert!(!is_cargo_integration_test_target_path(&PathBuf::from(
            "tests/common/foo-bar.rs"
        )));
        assert!(!is_cargo_integration_test_target_path(&PathBuf::from(
            "tests/common/mod.rs"
        )));
        // Ordinary library source is not an integration-test target.
        assert!(!is_cargo_integration_test_target_path(&PathBuf::from(
            "src/lib.rs"
        )));
    }

    #[test]
    fn client_boundary_dir_segment_match_issue4682() {
        // The issue's exact reproducer path.
        assert!(is_in_client_boundary_dir(&PathBuf::from(
            "packages/richtext-lexical/src/lexical/config/client/loader.ts"
        )));
        assert!(is_in_client_boundary_dir(&PathBuf::from(
            "src/client/loader.ts"
        )));
        // Segment match only: `client-utils/` and `myclient.ts` are not a
        // `client/` directory segment.
        assert!(!is_in_client_boundary_dir(&PathBuf::from(
            "src/client-utils/loader.ts"
        )));
        assert!(!is_in_client_boundary_dir(&PathBuf::from(
            "src/lib/myclient.ts"
        )));
        assert!(!is_in_client_boundary_dir(&PathBuf::from(
            "src/lib/config.ts"
        )));
    }

    #[test]
    fn build_artifact_content_hash_bundles_issue5419() {
        // Content-hash-named Vite/Rollup bundles in build-output and static-asset
        // dirs are generated build artifacts.
        assert!(is_build_artifact_path(&PathBuf::from(
            "website/public/demos/territory-wars/assets/index-CJXmzTYg.js"
        )));
        assert!(is_build_artifact_path(&PathBuf::from(
            "dist/assets/index-CJXmzTYg.js"
        )));
        assert!(is_build_artifact_path(&PathBuf::from(
            "dist/assets/vendor-a1b2c3d4.css"
        )));
        assert!(is_build_artifact_path(&PathBuf::from(
            "build/main-DeadBeef0.mjs"
        )));
        assert!(is_build_artifact_path(&PathBuf::from(
            ".output/public/chunk-abcd1234.js"
        )));
        // Hand-written source keeps both guards honest: a non-hash name in a
        // build/asset dir, and a hash-shaped name outside any build-output dir,
        // are both still analysed.
        assert!(!is_build_artifact_path(&PathBuf::from("public/widget.js")));
        assert!(!is_build_artifact_path(&PathBuf::from(
            "public/web-streams.js"
        )));
        assert!(!is_build_artifact_path(&PathBuf::from("src/index.js")));
        assert!(!is_build_artifact_path(&PathBuf::from(
            "src/index-CJXmzTYg.js"
        )));
        // A lowercase-only suffix is a word, not a content hash.
        assert!(!is_build_artifact_path(&PathBuf::from(
            "dist/assets/utils-helper.js"
        )));
        // A built-asset extension is required: a hash-named `.html`/`.map` is not.
        assert!(!is_build_artifact_path(&PathBuf::from(
            "dist/assets/index-CJXmzTYg.html"
        )));
    }

    #[test]
    fn vendored_source_banner_issue5407() {
        // proc-macro2's exact reproducer: a lone file in `src/` opening with a
        // "Vendored from" banner is a verbatim third-party copy.
        let banner = "// Vendored from rustc-literal-escaper v0.0.5\n\
                      // https://github.com/rust-lang/literal-escaper/tree/v0.0.5\n\
                      pub enum EscapeError { ZeroChars }\n";
        assert!(has_vendored_source_banner(banner));
        // "Copied from" is the equivalent phrasing.
        assert!(has_vendored_source_banner(
            "// Copied from upstream\npub enum E {}\n"
        ));
        // Case-insensitive, and other comment styles count.
        assert!(has_vendored_source_banner("# vendored from foo\n"));
        assert!(has_vendored_source_banner("/* Vendored from bar */\n"));
        // The marker must sit in the leading comment block, not deep in the body.
        let deep = "pub enum A {}\n\n\n\n\n// vendored from somewhere\n";
        assert!(!has_vendored_source_banner(deep));
        // An ordinary authored file has no banner.
        assert!(!has_vendored_source_banner(
            "// the public status enum\npub enum Status {}\n"
        ));
        // A non-comment line mentioning the phrase does not count.
        assert!(!has_vendored_source_banner(
            "let note = \"vendored from x\";\n"
        ));
    }

    #[test]
    fn typescript_language_file_excludes_plain_javascript() {
        for ts in ["a.ts", "a.tsx", "a.mts", "a.cts", "dir/Model.ts"] {
            assert!(
                is_typescript_language_file(&PathBuf::from(ts)),
                "{ts} should be TS"
            );
        }
        for js in ["a.js", "a.jsx", "a.mjs", "a.cjs", "dir/Model.js"] {
            assert!(
                !is_typescript_language_file(&PathBuf::from(js)),
                "{js} should not be TS"
            );
        }
        assert!(!is_typescript_language_file(&PathBuf::from("a.vue")));
        assert!(!is_typescript_language_file(&PathBuf::from("noext")));
    }

    #[test]
    fn test_and_benchmark_directories_ignore_the_file_name() {
        for path in ["tests/reset.sql", "db/fixtures/seed.sql", "e2e/seed.sql"] {
            assert!(is_in_test_directory(Path::new(path)), "{path}");
        }
        for path in [
            "migrations/V7__reset_speed_test.sql",
            "migrations/V9__ui.spec.sql",
            "tests.sql",
            "src/latest/reset.sql",
        ] {
            assert!(!is_in_test_directory(Path::new(path)), "{path}");
        }
        for path in ["benches/reset.sql", "db/benchmarks/load.sql"] {
            assert!(is_in_benchmark_directory(Path::new(path)), "{path}");
        }
        for path in [
            "migrations/V8__cpu_bench.sql",
            "bench.sql",
            "workbench/a.sql",
        ] {
            assert!(!is_in_benchmark_directory(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn cargo_bench_target_dir_is_outside_src() {
        assert!(is_cargo_bench_target_dir_path(Path::new(
            "benches/consts.rs"
        )));
        for path in [
            "src/benches/consts.rs",
            "src/reports/cpu_bench.rs",
            "tests/a.rs",
        ] {
            assert!(!is_cargo_bench_target_dir_path(Path::new(path)), "{path}");
        }
    }
}
