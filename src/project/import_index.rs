//! Cross-file import/export index built once per run.
//!
//! Rules that need cross-file visibility (unused exports, circular imports,
//! barrel-file detection) currently re-parse every file on demand or shell
//! out to Node-based tools (knip, madge). The in-process index lets native
//! rules answer "who imports `foo` from `src/util.ts`?" without either.
//!
//! How it works:
//! - `ImportIndex::build(files)` parses every indexable file once with
//!   tree-sitter. TS/JS/TSX are walked for `import_statement` /
//!   `export_statement`; Rust files are walked for `pub` items and `use`
//!   declarations.
//! - Exports are keyed by the absolute file path. For TS/JS both ES `export`
//!   declarations and CommonJS exports (`module.exports = { … }`,
//!   `exports.foo = …`) are indexed; a non-enumerable `module.exports = <expr>`
//!   records an opaque marker instead of named entries.
//! - For TS/JS: imports record the resolved absolute source path when the
//!   specifier is relative (`./foo`, `../bar`). Bare specifiers (`react`)
//!   are kept as-is.
//! - For Rust: `use crate::a::b::Sym` / `super::…` / `self::…` are resolved
//!   against a per-crate module graph rebuilt from `mod.rs` and `<name>.rs`
//!   conventions. External crates (`use serde::Deserialize`) stay
//!   unresolved.
//! - `symbol_usages` is computed by iterating imports after exports are
//!   known, linking each `(source_file, name)` pair to the importing sites.
//!
//! TS path resolution rules (relative specifiers only):
//! - `./foo` → `./foo.ts`, `./foo.tsx`, `./foo.js`, `./foo.jsx`,
//!   `./foo.mts`, `./foo.mjs`, `./foo/index.ts`, …
//! - First match wins; non-resolving specifiers are dropped from the index
//!   (they can't contribute cross-file usage anyway).
//!
//! Rust path resolution rules:
//! - `crate::` roots at the nearest `lib.rs` / `main.rs` ancestor.
//! - `super::` roots at the parent module of the importing file.
//! - `self::` roots at the module of the importing file.
//! - Each path segment is resolved via the module graph: a `mod foo;`
//!   declaration in `m.rs` looks for `foo.rs` or `foo/mod.rs` next to `m.rs`
//!   (or inside the directory of a crate root / `mod.rs`). The last segment
//!   is the symbol name in the resolved file.
//!
//! Limitations (deliberate):
//! - No node_modules resolution — bare specifiers are not cross-file indexed.
//! - `export * from './m'` records a re-export marker but does NOT transitively
//!   flatten symbols; consumers that need transitive export sets must handle
//!   that themselves.
//! - Rust `mod foo { … }` inline modules are not tracked; only file-backed
//!   modules (`mod foo;`) participate in the module graph.

use rustc_hash::{FxHashMap, FxHashSet};
use std::path::{Path, PathBuf};

use oxc_resolver::{
    ResolveOptions, Resolver, TsconfigDiscovery, TsconfigOptions, TsconfigReferences,
};
use rayon::prelude::*;
use tree_sitter::Node;

use crate::cross_file_cache::{CacheDir, CanonicalPaths, Consumer, FileVisit, PerFile};
use crate::files::{Language, SourceFile};
use crate::parsing::SharedParse;
use crate::rules::no_implicit_deps::is_bare_specifier;
use crate::rules::walker::walk_tree;

/// Kind of an exported symbol. Tracks syntactic shape, not type — `Function`
/// means it was declared with `function`, `Class` with `class`, etc. `Value`
/// covers `const`/`let`/`var` bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ExportKind {
    /// `export default …`
    Default,
    /// `function` / `class` / `const …` / `let …` / `var …` / `enum` / `type` / `interface`.
    Named,
    /// `export { name } from './m'` or `export * as ns from './m'`.
    ReExport,
    /// `export * from './m'` — no specific name, re-exports everything.
    StarReExport,
    /// Rust-only: `pub mod foo;` — makes a submodule visible. Has no
    /// TS/JS analogue (module declarations don't re-export symbols on their
    /// own; they expose the submodule as a namespace).
    Module,
    /// CommonJS `module.exports = <non-enumerable>` (an identifier, call,
    /// function, class, `require(...)`, spread, …). The module's named-export
    /// set cannot be enumerated statically, so consumers that verify a named
    /// import against the export set must skip verification rather than treat
    /// the set as empty. Carries no name.
    OpaqueCjs,
}

/// One exported symbol at a source location.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExportedSymbol {
    /// Local name visible to importers. For `export default` this is
    /// `"default"` regardless of the original identifier.
    pub name: String,
    pub kind: ExportKind,
    /// 1-based line number of the `export` keyword.
    pub line: usize,
    /// Only populated for `ReExport` / `StarReExport` — the (possibly
    /// resolved) source path or raw specifier.
    pub reexport_source: Option<String>,
    /// Parameter names for function exports (empty for non-functions).
    pub params: Vec<String>,
    /// `true` for `export type Foo` / `export interface Foo` — pure type
    /// exports that live only in the TypeScript namespace and emit no runtime
    /// JS. TypeScript allows `export const X` and `export type X` to coexist
    /// under the same name (value namespace vs. type namespace), so callers
    /// must group by `(name, is_type_only)` rather than `name` alone.
    pub is_type_only: bool,
    /// Source binding for `export { local as exported }` (and the re-export
    /// form `export { local as exported } from './m'`): the `local` side, when
    /// it differs from `name`. Also the referenced binding of a bare-identifier
    /// default export (`export default i18n` → `Some("i18n")`). `None` for
    /// declaration exports, plain `export { x }`, and any non-identifier default
    /// (`export default 42` / `function` / `class` / `{}` / a call). Lets callers
    /// tell that the `default` export is an alias of a named binding
    /// (`export { Foo as default }` or `export default Foo`) rather than an
    /// unrelated default that merely coexists with a named `Foo`.
    pub local_name: Option<String>,
    /// `true` when this is a single `const`/`let`/`var` binding initialized
    /// directly with a string, number, or boolean literal (`export const X =
    /// "lit"`). The exported value's bytes are then fully present in the module
    /// source, so a consumer comparing against it leaks nothing through timing —
    /// the cross-file analogue of `oxc_helpers::expression_is_or_resolves_to_literal`.
    /// `false` for any other export shape (destructuring binding, function,
    /// class, call/member/template/compound initializer, re-export, type).
    pub is_primitive_literal: bool,
    /// `true` when this is a single `const`/`let`/`var` binding initialized
    /// directly with a Vue ref factory call — `ref()` / `shallowRef()` /
    /// `customRef()` / `computed()` (the `oxc_helpers::VUE_REF_FACTORIES` set).
    /// The exported value is a `Ref<T>` wrapper whose `.value` property is the
    /// intended mutation point, so a consumer's `<import>.value = x` write is a
    /// reactive write, not a plain object-property mutation — the cross-file
    /// analogue of `oxc_helpers::is_vue_ref_binding`. `false` for any other
    /// export shape (destructuring binding, function, class, non-factory or
    /// compound initializer, re-export, type).
    pub is_vue_ref_factory: bool,
    /// `true` when this is a single `const`/`let`/`var` binding initialized
    /// directly with a Pinia `defineStore(...)` factory call
    /// (`oxc_helpers::PINIA_STORE_FACTORY`). The exported value is a store
    /// *factory* whose `useXStore()` result is a reactive store instance whose
    /// state properties are the intended mutation point, so a consumer's
    /// `<store>.x = y` write is a reactive write, not a plain object-property
    /// mutation — the cross-file analogue of `oxc_helpers::is_pinia_store_binding`.
    /// `false` for any other export shape (destructuring binding, function, class,
    /// non-factory or compound initializer, re-export, type).
    pub is_pinia_store_factory: bool,
    /// `true` when this is a single `const`/`let`/`var` binding initialized
    /// directly with a Vue deep `reactive(...)` call. The exported value is a
    /// reactive proxy: its properties are the intended mutation point, and
    /// reading one returns the property's own value rather than a trackable
    /// source — the cross-file analogue of the local `reactive()` binding
    /// `oxc_helpers::is_vue_deep_reactive_receiver` resolves. `shallowReactive`
    /// is excluded: its proxy converts only the root level, so it answers a
    /// different question and would be wrong to conflate here. `false` for any
    /// other export shape (destructuring binding, function, class, non-factory
    /// or compound initializer, re-export, type).
    pub is_vue_reactive_object: bool,
    /// How many leading arguments this export binds to *positional* parameters,
    /// when it is a callable whose parameter list is statically visible — a
    /// `function` declaration, or a `const`/`let`/`var` binding initialized
    /// directly with an arrow or function expression. `Some(0)` when it declares
    /// no positional parameter, including a lone rest (`(...args)`), a sink that
    /// never names one; `Some(n)` for `n` positional parameters and no rest.
    /// `None` for every non-callable export (class, type, enum, re-export,
    /// non-function binding) and when a rest *follows* positional parameters
    /// (`(x, ...rest)`, where `rest` absorbs every further argument) — arity is
    /// then unknown or unbounded. The cross-file analogue of
    /// `oxc_helpers::bound_positional_params`; read it through
    /// [`ExportedSymbol::binds_at_most`].
    pub bound_positional_params: Option<u8>,
    /// The positional-parameter bound of every callable *member* this export
    /// declares, paired with its name — `[("create", 1)]` for a factory object
    /// exposing `create(column: string)`. Populated for a single-identifier
    /// `const`/`let`/`var` binding whose members are statically visible: from its
    /// declared object type (an inline type literal, or a module-local
    /// `type`/`interface` it names, `Readonly<…>` unwrapped) or from a direct
    /// object-literal initializer. Lets a consumer bound the arity of
    /// `<import>.<member>` passed bare to an array-iterator method. An absent
    /// member — every member of any other export shape included — means unknown
    /// arity, never "unbounded".
    ///
    /// Resolving it needs the module's type declarations, so only the oxc
    /// extractor computes it; the tree-sitter path (Vue SFC script blocks)
    /// leaves it empty, which is the same conservative "unknown" state.
    pub callable_member_bounds: Vec<(String, u8)>,
    /// `true` when this is a single `const` binding whose initializer is a string
    /// literal or a substitution-free template literal (`export const X = "lit"`).
    /// The exported value is then a compile-time-fixed string — the cross-file
    /// analogue of the same-file const-string predicate in
    /// `security_detect_non_literal_regexp`. Unlike `is_primitive_literal`, this
    /// requires `const` (a `let`/`var` binding can be reassigned) and excludes
    /// number/boolean literals, matching that rule's stricter "provably-static
    /// string pattern" contract. `false` for every other export shape.
    pub is_string_literal_const: bool,
}

impl ExportedSymbol {
    /// `true` when this export is a callable whose positional parameters absorb
    /// at most the first `n` arguments passed to it, so a caller supplying more
    /// than `n` — an array-iterator method injecting `index`/`array` after the
    /// per-iteration values — cannot land one in a declared parameter. `false`
    /// when the export is not a statically-visible callable: unknown arity is
    /// never a bound.
    #[must_use]
    pub fn binds_at_most(&self, n: u8) -> bool {
        self.bound_positional_params.is_some_and(|bound| bound <= n)
    }

    /// `true` when this export declares `member` as a callable whose positional
    /// parameters absorb at most the first `n` arguments passed to it. `false`
    /// when the member is absent from [`ExportedSymbol::callable_member_bounds`]:
    /// unknown arity is never a bound.
    #[must_use]
    pub fn member_binds_at_most(&self, member: &str, n: u8) -> bool {
        self.callable_member_bounds
            .iter()
            .any(|(name, bound)| name == member && *bound <= n)
    }
}

/// Kind of an imported symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ImportKind {
    /// `import foo from '…'`
    Default,
    /// `import { foo } from '…'` / `import { foo as bar } from '…'`
    Named,
    /// `import * as foo from '…'`
    Namespace,
    /// `import '…'` — side effect only.
    SideEffect,
}

/// One imported symbol at a source location.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ImportedSymbol {
    /// Local binding name in the importing file. For `import { a as b }`
    /// this is `"b"`. For side-effect imports this is empty.
    pub local_name: String,
    /// Original export name at the source — for `import { a as b }` this is
    /// `"a"`. Equal to `local_name` when no renaming occurred.
    pub imported_name: String,
    pub kind: ImportKind,
    /// Raw specifier as it appears in source (`'./foo'`, `'react'`).
    pub specifier: String,
    /// Absolute resolved path when `specifier` is relative and resolves to a
    /// file that exists in the input set. `None` for bare specifiers.
    pub source_path: Option<PathBuf>,
    /// 1-based line number of the `import` keyword.
    pub line: usize,
    /// `import type { X }` or `import { type X }` — value never needed at runtime.
    pub is_type_only: bool,
    /// `true` when the binding is read as a value during the importer's
    /// top-level (module-evaluation) execution. `false` when every reference is
    /// erased (type position) or deferred (inside a function/arrow body — e.g. a
    /// method body or a lazy decorator thunk `() => User`), so the value is never
    /// accessed before the importer finishes evaluating. Only such runtime-value
    /// edges can form an initialization cycle; type-only / deferred-only edges
    /// cannot. Defaults to `true` for index paths that do not compute usage
    /// (Rust / Vue / Markdown), preserving their prior cycle behavior.
    pub is_runtime_value: bool,
    /// `true` when this edge originates from a dynamic `import()` call
    /// expression (`() => import('./x')`, `await import('./x')`) rather than a
    /// static `import` declaration. A dynamic import is a deferred, code-split,
    /// asynchronous load: it does not evaluate its target at the importer's
    /// module-evaluation time, so it cannot participate in a module-init cycle.
    /// It is excluded from the cycle-detection adjacency in `compute_cycles`
    /// (like `import type`), but stays in the graph for every other consumer
    /// (specifier resolution, usage, unresolved-import).
    pub is_dynamic: bool,
}

/// One use-site of a cross-file exported symbol — i.e. a matching import.
#[derive(Debug, Clone)]
pub struct Usage {
    /// Absolute path of the file that imports the symbol.
    pub importer: PathBuf,
    /// Local binding name in the importer (may differ from the exported name
    /// via `as` renaming).
    pub local_name: String,
    /// 1-based line number of the import.
    pub line: usize,
}

/// Whether an identifier reference is invoked with `new` or as a plain call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CallKind {
    /// `new Foo(...)`
    New,
    /// `Foo(...)`
    Call,
}

/// A concrete call-site of a cross-file exported symbol in an importing file.
/// Distinct from `Usage` (which is per-import-statement) — one import can
/// produce many call sites.
#[derive(Debug, Clone)]
pub struct CallSite {
    /// Absolute path of the file containing the call.
    pub path: PathBuf,
    /// 1-based line number of the call expression.
    pub line: usize,
    /// 1-based column of the call expression.
    pub column: usize,
    /// Byte offset of the call expression in the file.
    pub byte_offset: usize,
    /// Byte length of the call expression.
    pub byte_len: usize,
    pub kind: CallKind,
    /// Argument names at call site (None if not a simple identifier).
    pub args: Vec<Option<String>>,
}

/// Aggregated info about a bare specifier (npm package) across all files.
#[derive(Debug, Clone, Default)]
pub struct BareSpecifierInfo {
    /// Every import from this package is `import type` — no runtime dependency.
    pub type_only: bool,
}

/// Snapshot of exports, imports, and cross-file symbol usages for the input
/// set. Frozen after `build` — all fields are read-only for rule consumers.
#[derive(Debug, Default)]
pub struct ImportIndex {
    exports: FxHashMap<PathBuf, Vec<ExportedSymbol>>,
    imports: FxHashMap<PathBuf, Vec<ImportedSymbol>>,
    /// `(exporting_file, exported_name)` → every importer that pulls it in.
    /// Populated after re-export propagation so barrel usages flow through.
    symbol_usages: FxHashMap<(PathBuf, String), Vec<Usage>>,
    /// `(exporting_file, exported_name)` → every cross-file call/new site that
    /// references it. Populated only for named + default imports that resolve
    /// to a known exporting file. Namespace imports (`import * as ns`) and
    /// member-access calls (`ns.Foo()`) are not tracked.
    call_sites: FxHashMap<(PathBuf, String), Vec<CallSite>>,
    /// Bare specifiers (npm package names) seen across all files, mapped to
    /// whether ALL imports from that package are type-only.
    bare_specifiers: FxHashMap<String, BareSpecifierInfo>,
    /// Strongly connected components with >1 member (import cycles).
    cycles: Vec<Vec<PathBuf>>,
    /// Raw discovered path → canonical absolute path. Built from the
    /// canonicalization already performed during extraction, so cross-file
    /// rules look up `ctx.path`'s canonical form with an O(1) map hit instead
    /// of a per-file `std::fs::canonicalize` syscall.
    canonical: FxHashMap<PathBuf, PathBuf>,
    /// Distinct importing files per exporting (canonical) path. Precomputed
    /// reverse edge of `imports` so `get_importers` / `importer_count` are
    /// O(1) lookups rather than a full scan of every file's imports.
    importers: FxHashMap<PathBuf, Vec<PathBuf>>,
    /// Lexicographically smallest indexed (canonical) path, or `None` when no
    /// file was indexed. Once-per-project rules anchor on this; precomputing it
    /// avoids an O(N) `indexed_paths().min()` scan on every file.
    min_indexed: Option<PathBuf>,
    /// Canonical paths reached by at least one namespace import
    /// (`import * as ns from './m'`). `dead-export` treats every export of such
    /// a module as live; precomputing the set avoids an O(N) `get_imports_to`
    /// scan per file.
    namespace_imported: FxHashSet<PathBuf>,
    /// `(re-exporting file, exported name)` → resolved origin file of a
    /// `export { name } from './m'`. Only relative specifiers that resolve to an
    /// indexed file are recorded. Lets rules tell a re-export *chain* (one
    /// barrel re-exporting through another) from independent barrels that both
    /// re-export the same name.
    reexport_targets: FxHashMap<(PathBuf, String), PathBuf>,
    /// Re-exporting file → resolved source files of its `export … from './m'`
    /// declarations (both `export { x } from` and `export * from`). A barrel
    /// reached through the import graph keeps the files it re-exports reachable,
    /// so reachability traversal follows these edges as well as import edges.
    reexport_edges: FxHashMap<PathBuf, Vec<PathBuf>>,
    /// The wildcard half of [`reexport_edges`]: re-exporting file → resolved
    /// source files of its `export * from './m'` declarations. A wildcard
    /// re-export republishes the origin's *whole* export list under no name of
    /// its own, so a rule reasoning about which symbols a barrel publishes needs
    /// these edges separately from the named ones.
    star_edges: FxHashMap<PathBuf, Vec<PathBuf>>,
    /// Canonical directories referenced by a template-literal dynamic import
    /// (`import(\`./locales/${lang}\`)`). The runtime path is computed, so any
    /// file under such a directory is reachable and its exports are live —
    /// `unused-file` and `dead-export` must not flag them.
    dynamic_import_dirs: Vec<PathBuf>,
    /// Rust-only: declaring `.rs` file → the files it includes via `mod foo;`.
    /// Reachability traverses these so a crate root reaches every `mod.rs` and
    /// submodule file in its module tree, which `mod foo;` (unlike a `use`
    /// import) does not record as an import edge.
    mod_edges: FxHashMap<PathBuf, Vec<PathBuf>>,
    /// Rust-only: every file some `mod foo;` resolves to.
    rust_mod_children: FxHashSet<PathBuf>,
    /// Rust-only: names of `mod foo;` declarations that resolved to no file
    /// (inline-module nesting, `cfg_attr` paths): `rust-orphan-module` leaves a
    /// file so named alone rather than guess.
    rust_unresolved_mod_names: FxHashSet<String>,
    /// Rust-only: directories whose modules an `include!` or a macro may declare.
    rust_opaque_mod_dirs: FxHashSet<PathBuf>,
    /// Rust-only: indexed files Cargo builds as crate roots by convention.
    /// See [`is_conventional_rust_crate_root`].
    rust_crate_roots: Vec<PathBuf>,
    /// Rust-only: canonical file → the enums it declares, for files whose
    /// source passes [`crate::project::source_declares_enum`].
    rust_enums: FxHashMap<PathBuf, FxHashMap<String, crate::project::EnumDecl>>,
    /// Augmented (canonical) file → member names contributed to it by every
    /// `declare module '<specifier>' { … }` block in the project that resolves
    /// to it. TypeScript merges these members into the module's exports, so a
    /// named import of one resolves even though the augmented file's own source
    /// never declares it. `import-named` folds these into the module's export
    /// set before checking a named import.
    augmented_exports: FxHashMap<PathBuf, FxHashSet<String>>,
    /// The DOM tree-mutation method names any indexed TS/JS/TSX file declares as
    /// class methods, unioned across the project. A project-defined `appendChild`
    /// / `removeChild` signals the project owns a tree type whose nodes are
    /// mutated via that method rather than the DOM `Node` API, so
    /// `prefer-dom-node-append` / `prefer-dom-node-remove` must not suggest the
    /// DOM-only `parent.append()` / `child.remove()` anywhere in the project (the
    /// call site and the class definition routinely live in different files).
    dom_tree_methods: DomTreeMethods,
    /// Canonical paths that are part of the Next.js client graph: every file a
    /// `"use client"` module reaches transitively through import / re-export
    /// edges, plus the client modules themselves. Precomputed once (a single
    /// forward traversal seeded from the directive-bearing files) so RSC
    /// classification is an O(1) set lookup rather than a per-file graph walk.
    /// Empty when no indexed file carries the directive.
    client_reachable: FxHashSet<PathBuf>,
}

impl ImportIndex {
    /// Parse every indexable file in `files` and build the index. TS/JS/TSX and
    /// Rust files are parsed directly. A Vue SFC's `<script>` / `<script setup>`
    /// block is extracted and re-parsed so the SFC participates as both an
    /// importer and an exporter in the graph. Markdown and HTML contribute only
    /// the cross-file references they declare.
    #[must_use]
    pub fn build(files: &[&SourceFile]) -> Self {
        let pass = IndexPass::new(files, None);
        let canonical = crate::cross_file_cache::canonicalize_all(pass.files());
        crate::cross_file_cache::prepass(&[&pass], &canonical);
        pass.finish(&canonical)
    }

    /// `per_file_raw` holds each extracted file's spelled path, canonical
    /// path and extract.
    fn build_from_extracts(per_file_raw: Vec<(PathBuf, PathBuf, FileExtract)>) -> Self {
        // Raw → canonical map. Lets cross-file rules canonicalize `ctx.path`
        // with a map hit.
        let mut canonical: FxHashMap<PathBuf, PathBuf> =
            FxHashMap::with_capacity_and_hasher(per_file_raw.len(), Default::default());
        let mut rust_enums: FxHashMap<PathBuf, FxHashMap<String, crate::project::EnumDecl>> =
            FxHashMap::default();
        let per_file: Vec<(PathBuf, FileExtract)> = per_file_raw
            .into_iter()
            .map(|(raw, canon, mut extract)| {
                canonical.insert(raw, canon.clone());
                if !extract.rust_enums.is_empty() {
                    rust_enums.insert(canon.clone(), std::mem::take(&mut extract.rust_enums));
                }
                (canon, extract)
            })
            .collect();

        let mut exports: FxHashMap<PathBuf, Vec<ExportedSymbol>> = FxHashMap::default();
        let mut imports: FxHashMap<PathBuf, Vec<ImportedSymbol>> = FxHashMap::default();
        let mut file_calls: FxHashMap<PathBuf, Vec<LocalCall>> = FxHashMap::default();
        let known_paths: FxHashSet<PathBuf> = per_file.iter().map(|(p, _)| p.clone()).collect();

        // Rust resolution is more involved than TS: specifiers are not file
        // paths but module paths (`crate::a::b::Sym`) that need a module graph
        // built from `mod foo;` declarations. Build it once here.
        let mut rust_graph = RustModuleGraph::build(&per_file, &known_paths);
        // Module-inclusion edges (`mod foo;`) for reachability — captured before
        // `rust_graph` is moved into the parallel resolve closure below.
        let mod_edges = rust_graph.mod_edges();
        let rust_mod_children: FxHashSet<PathBuf> = mod_edges.values().flatten().cloned().collect();
        let rust_unresolved_mod_names = std::mem::take(&mut rust_graph.unresolved_mod_names);
        let rust_opaque_mod_dirs = std::mem::take(&mut rust_graph.opaque_mod_dirs);
        let rust_crate_roots: Vec<PathBuf> = per_file
            .iter()
            .map(|(p, _)| p)
            .filter(|p| is_conventional_rust_crate_root(p))
            .cloned()
            .collect();

        // Load module resolver (tsconfig paths + node_modules) for TS resolution.
        // Discovers all tsconfigs reachable from the indexed files so each
        // sub-project gets its own path aliases.
        let path_resolver = OxcPathResolver::discover(&known_paths);

        // First pass: resolve each import's specifier to a concrete file. This
        // is disk-bound — relative-specifier resolution stat-probes `./foo.ts`,
        // `./foo/index.ts`, … — and fully independent per file, so run it across
        // the rayon pool. The resolvers it reads (`rust_graph`, `known_paths`,
        // `path_resolver`) are immutable and `Sync`. Map insertion below stays
        // sequential: it's pure in-memory work and would only contend on locks.
        type Resolved = (
            PathBuf,
            FileExtract,
            Vec<PathBuf>,
            Vec<(PathBuf, Vec<String>)>,
        );
        let resolved: Vec<Resolved> = per_file
            .into_par_iter()
            .map(|(path, mut extract)| {
                let is_rust = matches!(path.extension().and_then(|e| e.to_str()), Some("rs"));
                for imp in &mut extract.imports {
                    if is_rust {
                        if let Some(resolved) = rust_graph.resolve(&path, &imp.specifier) {
                            imp.source_path = Some(resolved);
                        }
                    } else if let Some(resolved) =
                        resolve_specifier(&path, &imp.specifier, &known_paths, &path_resolver)
                    {
                        imp.source_path = Some(resolved);
                    }
                }
                // Expand each `import.meta.glob(pattern)` into namespace-import
                // edges. Vite pulls in every project module matching the pattern
                // and exposes its namespace, so each matched file is consumed as
                // a whole module — the same edge shape as `import * as ns`, which
                // marks all of the target's exports live. An eager glob is a
                // static namespace import, evaluated with this module; a lazy one
                // (Vite's default) expands to `() => import(…)` thunks, so its
                // edges are deferred code-split loads and carry `is_dynamic` like
                // a dynamic `import()`.
                if !is_rust && !extract.glob_imports.is_empty() {
                    let glob_edges: Vec<ImportedSymbol> = extract
                        .glob_imports
                        .iter()
                        .flat_map(|glob| {
                            resolve_glob_import_targets(
                                &path,
                                &glob.pattern,
                                &known_paths,
                                &path_resolver,
                            )
                            .into_iter()
                            .map(move |target| ImportedSymbol {
                                local_name: String::new(),
                                imported_name: "*".into(),
                                kind: ImportKind::Namespace,
                                specifier: glob.pattern.clone(),
                                source_path: Some(target),
                                line: glob.line,
                                is_type_only: false,
                                is_runtime_value: true,
                                is_dynamic: !glob.is_eager,
                            })
                        })
                        .collect();
                    extract.imports.extend(glob_edges);
                }
                // Resolve each template-literal dynamic-import directory prefix
                // against the importer's directory into a canonical directory.
                let dyn_dirs: Vec<PathBuf> = extract
                    .dynamic_dirs
                    .iter()
                    .filter_map(|rel| resolve_dynamic_dir(&path, rel))
                    .collect();
                // Resolve each `declare module '<specifier>'` augmentation's
                // specifier against the declaring file into the augmented file.
                // Only augmentations whose specifier resolves to an indexed file
                // can be folded into that file's export set. (Rust has no
                // module-augmentation concept, so this is empty there.)
                let augmentations: Vec<(PathBuf, Vec<String>)> = if is_rust {
                    Vec::new()
                } else {
                    extract
                        .module_augmentations
                        .iter()
                        .filter_map(|aug| {
                            resolve_specifier(&path, &aug.specifier, &known_paths, &path_resolver)
                                .map(|target| (target, aug.members.clone()))
                        })
                        .collect()
                };
                (path, extract, dyn_dirs, augmentations)
            })
            .collect();

        let mut dynamic_import_dirs: Vec<PathBuf> = Vec::new();
        let mut dom_tree_methods = DomTreeMethods::default();
        let mut augmented_exports: FxHashMap<PathBuf, FxHashSet<String>> = FxHashMap::default();
        // Seeds for the Next.js client-graph traversal: files opening with a
        // `"use client"` directive.
        let mut client_seeds: FxHashSet<PathBuf> = FxHashSet::default();
        for (path, extract, dyn_dirs, augmentations) in resolved {
            dom_tree_methods.merge(extract.dom_tree_methods);
            if extract.has_use_client {
                client_seeds.insert(path.clone());
            }
            exports.insert(path.clone(), extract.exports);
            imports.insert(path.clone(), extract.imports);
            file_calls.insert(path, extract.calls);
            dynamic_import_dirs.extend(dyn_dirs);
            for (target, members) in augmentations {
                augmented_exports.entry(target).or_default().extend(members);
            }
        }
        dynamic_import_dirs.sort();
        dynamic_import_dirs.dedup();

        // Second pass: link imports → exports via symbol_usages. Only named
        // and default imports link cleanly; namespace imports touch every
        // export and are left to callers (we'd otherwise balloon the map).
        let mut symbol_usages: FxHashMap<(PathBuf, String), Vec<Usage>> = FxHashMap::default();
        for (importer, imps) in &imports {
            for imp in imps {
                let Some(src) = &imp.source_path else {
                    continue;
                };
                let exported_name = match imp.kind {
                    ImportKind::Default => "default".to_string(),
                    ImportKind::Named => imp.imported_name.clone(),
                    ImportKind::Namespace | ImportKind::SideEffect => continue,
                };
                symbol_usages
                    .entry((src.clone(), exported_name))
                    .or_default()
                    .push(Usage {
                        importer: importer.clone(),
                        local_name: imp.local_name.clone(),
                        line: imp.line,
                    });
            }
        }

        // Third pass: link call-sites → exports via call_sites. For each
        // importer, build a map (local_name → (exporting_file, exported_name))
        // from its named/default imports, then translate each collected
        // `new Foo(...)` / `Foo(...)` whose callee matches a local binding.
        let mut call_sites: FxHashMap<(PathBuf, String), Vec<CallSite>> = FxHashMap::default();
        for (importer, imps) in &imports {
            let Some(calls) = file_calls.get(importer) else {
                continue;
            };
            let mut local_to_source: FxHashMap<String, (PathBuf, String)> = FxHashMap::default();
            for imp in imps {
                let Some(src) = &imp.source_path else {
                    continue;
                };
                let exported_name = match imp.kind {
                    ImportKind::Default => "default".to_string(),
                    ImportKind::Named => imp.imported_name.clone(),
                    ImportKind::Namespace | ImportKind::SideEffect => continue,
                };
                local_to_source.insert(imp.local_name.clone(), (src.clone(), exported_name));
            }
            if local_to_source.is_empty() {
                continue;
            }
            for call in calls {
                let Some((src, exported)) = local_to_source.get(&call.local_name) else {
                    continue;
                };
                call_sites
                    .entry((src.clone(), exported.clone()))
                    .or_default()
                    .push(CallSite {
                        path: importer.clone(),
                        line: call.line,
                        column: call.column,
                        byte_offset: call.byte_offset,
                        byte_len: call.byte_len,
                        kind: call.kind,
                        args: call.args.clone(),
                    });
            }
        }

        // Resolve each `export … from './m'` to its origin file. Reuses the
        // same specifier resolver as imports so tsconfig aliases and extension
        // probing stay consistent. Only relative specifiers that land on an
        // indexed file are recorded. `star_edges` keeps the `export * from`
        // subset so re-export propagation can flow barrel usages into the
        // wildcard-re-exported origins (named edges are matched separately by
        // `propagate_reexports`).
        let mut reexport_targets: FxHashMap<(PathBuf, String), PathBuf> = FxHashMap::default();
        let mut reexport_edges: FxHashMap<PathBuf, Vec<PathBuf>> = FxHashMap::default();
        let mut star_edges: FxHashMap<PathBuf, Vec<PathBuf>> = FxHashMap::default();
        for (path, exps) in &exports {
            for exp in exps {
                if !matches!(exp.kind, ExportKind::ReExport | ExportKind::StarReExport) {
                    continue;
                }
                let Some(spec) = &exp.reexport_source else {
                    continue;
                };
                let Some(origin) = resolve_specifier(path, spec, &known_paths, &path_resolver)
                else {
                    continue;
                };
                if matches!(exp.kind, ExportKind::ReExport) {
                    reexport_targets.insert((path.clone(), exp.name.clone()), origin.clone());
                } else {
                    let star = star_edges.entry(path.clone()).or_default();
                    if !star.contains(&origin) {
                        star.push(origin.clone());
                    }
                }
                let edges = reexport_edges.entry(path.clone()).or_default();
                if !edges.contains(&origin) {
                    edges.push(origin);
                }
            }
        }

        // Fourth pass: propagate re-exports. When barrel.ts does
        // `export { X } from './impl'`, usages on barrel flow to impl; the same
        // applies to `export * from './impl'` for whichever name `impl` exports.
        propagate_reexports(&exports, &reexport_targets, &star_edges, &mut symbol_usages);

        // Fifth pass: collect bare specifiers (npm packages).
        let bare_specifiers = collect_bare_specifiers(&imports);

        // Sixth pass: Tarjan SCC for cycle detection.
        let cycles = compute_cycles(&imports);

        // Reverse edge: distinct importing files per exporting path. One entry
        // per (source, importer) pair — multiple imports of the same source
        // from one file collapse to a single importer (matching the old
        // `get_importers` scan semantics).
        let mut importers: FxHashMap<PathBuf, Vec<PathBuf>> = FxHashMap::default();
        let mut namespace_imported: FxHashSet<PathBuf> = FxHashSet::default();
        for (importer, imps) in &imports {
            let mut seen: FxHashSet<&Path> = FxHashSet::default();
            for imp in imps {
                if let Some(src) = &imp.source_path {
                    if seen.insert(src.as_path()) {
                        importers
                            .entry(src.clone())
                            .or_default()
                            .push(importer.clone());
                    }
                    if imp.kind == ImportKind::Namespace {
                        namespace_imported.insert(src.clone());
                    }
                }
            }
        }

        // A namespace import of a barrel (`import * as ns from <barrel>`) reads
        // the barrel's whole namespace as `ns.*`, which includes every module it
        // pulls in via `export * from './m'`. Propagate namespace-import liveness
        // down the `export *` chain so each such origin module's entire export
        // surface counts as reachable — the `import * as x from './barrel';
        // Object.keys(x).forEach(...)` global-registration pattern.
        propagate_namespace_imports_through_star_edges(&mut namespace_imported, &star_edges);

        // Anchor candidates exclude import-index-only languages (Markdown /
        // HTML): they are indexed for their imports but dispatched to no
        // lint engine, so a once-per-project rule anchored on one would never run.
        let min_indexed = exports
            .keys()
            .filter(|p| {
                !Language::from_path(p.as_path()).is_some_and(Language::is_import_index_only)
            })
            .min()
            .cloned();

        // Grow the client graph from the `"use client"` seeds over the forward
        // import / re-export edges, once, before rule dispatch.
        let client_reachable = compute_client_reachable(&client_seeds, &imports, &reexport_edges);

        Self {
            exports,
            imports,
            symbol_usages,
            call_sites,
            bare_specifiers,
            cycles,
            canonical,
            importers,
            min_indexed,
            namespace_imported,
            reexport_targets,
            reexport_edges,
            star_edges,
            dynamic_import_dirs,
            mod_edges,
            rust_mod_children,
            rust_unresolved_mod_names,
            rust_opaque_mod_dirs,
            rust_crate_roots,
            rust_enums,
            augmented_exports,
            dom_tree_methods,
            client_reachable,
        }
    }

    /// `true` when any indexed file declares a class method named `name`, where
    /// `name` is one of the tracked DOM tree-mutation methods (`appendChild` /
    /// `removeChild`). See [`ImportIndex::dom_tree_methods`].
    #[must_use]
    pub fn project_defines_dom_tree_method(&self, name: &str) -> bool {
        self.dom_tree_methods.contains(name)
    }

    /// Exports declared in `path`, or empty slice if the file isn't indexed.
    #[must_use]
    pub fn get_exports(&self, path: &Path) -> &[ExportedSymbol] {
        self.exports
            .get(self.canonical_key(path))
            .map_or(&[], Vec::as_slice)
    }

    /// Member names added to `path`'s module namespace by every project
    /// `declare module '<specifier>' { … }` augmentation that resolves to it, or
    /// an empty slice when `path` is not augmented. TypeScript merges these into
    /// the module's exports, so a named import of one is valid even though
    /// `path`'s own source never declares it.
    #[must_use]
    pub fn augmented_exports(&self, path: &Path) -> Option<&FxHashSet<String>> {
        self.augmented_exports.get(self.canonical_key(path))
    }

    /// Imports declared in `path`, or empty slice if the file isn't indexed.
    #[must_use]
    pub fn get_imports(&self, path: &Path) -> &[ImportedSymbol] {
        self.imports
            .get(self.canonical_key(path))
            .map_or(&[], Vec::as_slice)
    }

    /// Resolved origin files of `path`'s `export … from` declarations.
    #[must_use]
    pub fn reexport_origins(&self, path: &Path) -> &[PathBuf] {
        self.reexport_edges
            .get(self.canonical_key(path))
            .map_or(&[], Vec::as_slice)
    }

    /// `true` when `target` is the only indexed source file living directly in
    /// its parent directory (files in subdirectories are not counted). Such a
    /// lone `index` is the module itself organized across its own subtree, not
    /// a hub aggregating sibling modules.
    #[must_use]
    pub fn is_sole_file_in_dir(&self, target: &Path) -> bool {
        let target = self.canonical_key(target);
        let Some(dir) = target.parent() else {
            return false;
        };
        !self
            .exports
            .keys()
            .any(|p| p.as_path() != target && p.parent() == Some(dir))
    }

    /// Every importer pulling `symbol` from `path`. Empty slice when the
    /// symbol is unused across the indexed file set.
    #[must_use]
    pub fn get_usages(&self, path: &Path, symbol: &str) -> &[Usage] {
        self.symbol_usages
            .get(&(self.canonical_key(path).to_path_buf(), symbol.to_string()))
            .map_or(&[], Vec::as_slice)
    }

    /// Every cross-file call/new expression that references `symbol` exported
    /// from `path`. Distinct from `get_usages`: `get_usages` returns one entry
    /// per import statement, whereas this returns one entry per call-site.
    #[must_use]
    pub fn get_call_sites(&self, path: &Path, symbol: &str) -> &[CallSite] {
        self.call_sites
            .get(&(self.canonical_key(path).to_path_buf(), symbol.to_string()))
            .map_or(&[], Vec::as_slice)
    }

    /// Convenience: files that import from `path` at all (any symbol).
    #[must_use]
    pub fn get_importers(&self, path: &Path) -> Vec<&Path> {
        self.importers
            .get(self.canonical_key(path))
            .map(|v| v.iter().map(PathBuf::as_path).collect())
            .unwrap_or_default()
    }

    /// Number of distinct files importing from `path`. O(1) lookup against the
    /// precomputed reverse-edge map.
    #[must_use]
    pub fn importer_count(&self, path: &Path) -> usize {
        self.importers
            .get(self.canonical_key(path))
            .map_or(0, Vec::len)
    }

    /// Canonical absolute path for a discovered file path. Uses the raw →
    /// canonical map built during indexing (zero syscalls); falls back to a
    /// `std::fs::canonicalize` for paths absent from the index — the LSP
    /// single-file path and unit tests that construct `CheckCtx` by hand.
    #[must_use]
    pub fn canonical(&self, path: &Path) -> PathBuf {
        if let Some(c) = self.canonical.get(path) {
            return c.clone();
        }
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    /// Resolve `path` to the canonical spelling every entry in this index is
    /// keyed by, so a path-keyed accessor finds its entry no matter how the
    /// caller spells the file. Each indexed file's raw discovered path is
    /// recorded in `self.canonical` during extraction (zero syscalls), so a
    /// rule looking a file up by the raw `ctx.path` — relative under
    /// `comply <relative-dir>` — lands on the same absolute key the index
    /// stored. A path absent from the map is returned unchanged: an
    /// already-canonical path is itself the correct key, and a non-indexed path
    /// matches no entry either way. Unlike [`ImportIndex::canonical`] this never
    /// hits the filesystem, so it is safe on the per-node accessor hot path.
    fn canonical_key<'a>(&'a self, path: &'a Path) -> &'a Path {
        self.canonical.get(path).map_or(path, PathBuf::as_path)
    }

    /// Total number of indexed files — the denominator for ratio-based rules.
    #[must_use]
    pub fn total_files(&self) -> usize {
        self.exports.len()
    }

    /// Lexicographically smallest indexed (canonical) path among languages that
    /// are dispatched to a lint engine — import-index-only Markdown/HTML are
    /// excluded (see [`Language::is_import_index_only`]). Precomputed once;
    /// cross-file rules use it as a deterministic per-run anchor, so it must be a
    /// file some engine actually visits.
    #[must_use]
    pub fn min_indexed_path(&self) -> Option<&Path> {
        self.min_indexed.as_deref()
    }

    /// True when `path` is reached by at least one namespace import
    /// (`import * as ns from …`). O(1) set lookup.
    #[must_use]
    pub fn is_namespace_imported(&self, path: &Path) -> bool {
        self.namespace_imported.contains(self.canonical_key(path))
    }

    /// True when `path` is part of the Next.js client graph: it carries a
    /// `"use client"` directive itself, or some `"use client"` module reaches it
    /// transitively through import / re-export edges. App-router RSC
    /// classification consults this so a directive-less module below a client
    /// boundary is not mistaken for a server component. O(1) set lookup against
    /// the set precomputed in [`ImportIndex::build`].
    #[must_use]
    pub fn is_reachable_from_client(&self, path: &Path) -> bool {
        self.client_reachable.contains(self.canonical_key(path))
    }

    /// Every import site across the project that resolves to `path`.
    /// Unlike `get_importers` (one entry per importing file), this yields
    /// one entry per actual import statement and exposes `ImportKind` —
    /// rules that need to distinguish named from namespace imports consume
    /// this instead (e.g. `dead-export` treats namespace importers as
    /// "uses everything" because the per-name usage map doesn't populate
    /// for `import * as ns`).
    #[must_use]
    pub fn get_imports_to(&self, path: &Path) -> Vec<&ImportedSymbol> {
        let path = self.canonical_key(path);
        let mut out = Vec::new();
        for imps in self.imports.values() {
            for imp in imps {
                if imp.source_path.as_deref() == Some(path) {
                    out.push(imp);
                }
            }
        }
        out
    }

    /// True if `symbol` is exported by at least one indexed file.
    #[must_use]
    pub fn is_exported_anywhere(&self, symbol: &str) -> bool {
        self.exports
            .values()
            .any(|v| v.iter().any(|e| e.name == symbol))
    }

    /// Iterate every (path, exports) pair — used by rules that need to walk
    /// the full export surface (e.g. barrel-file detection).
    pub fn iter_exports(&self) -> impl Iterator<Item = (&Path, &[ExportedSymbol])> {
        self.exports
            .iter()
            .map(|(p, v)| (p.as_path(), v.as_slice()))
    }

    /// Iterate every imported symbol across all indexed files. Lets rules
    /// inspect import specifiers the index could not resolve to a concrete
    /// file (`source_path == None`), e.g. build-tool path aliases.
    pub fn iter_imports(&self) -> impl Iterator<Item = &ImportedSymbol> {
        self.imports.values().flat_map(|v| v.iter())
    }

    /// Bare specifiers (npm package names) collected from all imports.
    #[must_use]
    pub fn bare_specifiers(&self) -> &FxHashMap<String, BareSpecifierInfo> {
        &self.bare_specifiers
    }

    /// Resolved origin file of `export { name } from './m'` declared in `path`.
    /// `None` when the file declares no such re-export of `name`, or its
    /// specifier is bare / doesn't resolve to an indexed file.
    #[must_use]
    pub fn reexport_target(&self, path: &Path, name: &str) -> Option<&Path> {
        self.reexport_targets
            .get(&(self.canonical_key(path).to_path_buf(), name.to_string()))
            .map(PathBuf::as_path)
    }

    /// Every file that republishes `path`'s whole export list through
    /// `export * from`, following chains so a barrel wildcard-re-exporting
    /// another barrel is reported too. Empty when nothing wildcard-re-exports
    /// `path` — including for every file in a project that declares no
    /// `export * from` at all, which costs no allocation.
    ///
    /// A wildcard re-export names no symbol, so [`reexport_target`] cannot
    /// answer this; a rule deciding whether a barrel publishes `path`'s exports
    /// asks here.
    ///
    /// [`reexport_target`]: ImportIndex::reexport_target
    #[must_use]
    pub fn star_reexporters_of(&self, path: &Path) -> Vec<&Path> {
        if self.star_edges.is_empty() {
            return Vec::new();
        }
        let target = self.canonical_key(path);
        let mut found: Vec<&Path> = Vec::new();
        let mut frontier: Vec<&Path> = vec![target];
        let mut seen: FxHashSet<&Path> = FxHashSet::default();
        seen.insert(target);
        while let Some(current) = frontier.pop() {
            for (barrel, origins) in &self.star_edges {
                if origins.iter().any(|origin| origin == current) && seen.insert(barrel.as_path()) {
                    found.push(barrel.as_path());
                    frontier.push(barrel.as_path());
                }
            }
        }
        found
    }

    /// Files reachable from `roots` via import edges (BFS). Unreachable files
    /// in the indexed set are candidates for the `unused-file` rule.
    #[must_use]
    pub fn reachable_from(&self, roots: &[&Path]) -> FxHashSet<PathBuf> {
        let mut visited = FxHashSet::default();
        let mut queue: std::collections::VecDeque<PathBuf> =
            roots.iter().map(|p| p.to_path_buf()).collect();
        // Any file under a template-literal dynamic-import directory is reachable
        // at runtime: the substitution path resolves to one of these files, but
        // statically we cannot tell which, so the whole directory is referenced.
        for path in self.exports.keys() {
            if self.is_under_dynamic_import_dir(path) {
                queue.push_back(path.clone());
            }
        }
        while let Some(current) = queue.pop_front() {
            if !visited.insert(current.clone()) {
                continue;
            }
            for imp in self.get_imports(&current) {
                if let Some(src) = &imp.source_path
                    && !visited.contains(src)
                {
                    queue.push_back(src.clone());
                }
            }
            // A barrel reached here re-exports through `export … from './m'`;
            // its source files are reachable too.
            if let Some(edges) = self.reexport_edges.get(&current) {
                for src in edges {
                    if !visited.contains(src) {
                        queue.push_back(src.clone());
                    }
                }
            }
            // A Rust file reached here pulls submodules in via `mod foo;`; those
            // files (and their own submodules, transitively) are reachable too.
            if let Some(edges) = self.mod_edges.get(&current) {
                for src in edges {
                    if !visited.contains(src) {
                        queue.push_back(src.clone());
                    }
                }
            }
        }
        visited
    }

    /// True when `path` lives under a directory referenced by a template-literal
    /// dynamic import (`import(\`./locales/${lang}\`)`). The runtime path is
    /// computed, so any file under such a directory is reachable and every
    /// export of it is live — `unused-file` and `dead-export` must not flag it.
    #[must_use]
    pub fn is_under_dynamic_import_dir(&self, path: &Path) -> bool {
        let path = self.canonical_key(path);
        self.dynamic_import_dirs
            .iter()
            .any(|dir| path.starts_with(dir))
    }

    /// All import cycles (SCCs with 2+ members), computed once via Tarjan.
    #[must_use]
    pub fn cycles(&self) -> &[Vec<PathBuf>] {
        &self.cycles
    }

    /// Cycle containing `path`, if any.
    #[must_use]
    pub fn cycle_for(&self, path: &Path) -> Option<&[PathBuf]> {
        let path = self.canonical_key(path);
        self.cycles
            .iter()
            .find(|scc| scc.iter().any(|p| p == path))
            .map(|v| v.as_slice())
    }

    /// True when no TS/JS/TSX file was indexed. Cross-file rules use this
    /// to short-circuit in contexts that don't build a real index — the LSP
    /// path and unit tests constructed via `CheckCtx::for_test`.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.exports.is_empty() && self.imports.is_empty()
    }

    /// Every indexed TS/JS/TSX file path. Cross-file rules that need to
    /// re-parse every participant (e.g. `no-identical-functions`) iterate
    /// this — the index is the only place the per-run file set is retained
    /// after `ProjectCtx::load` returns.
    pub fn indexed_paths(&self) -> impl Iterator<Item = &Path> {
        self.exports.keys().map(PathBuf::as_path)
    }

    /// Every indexed Rust file that declares an enum, with those enums by name.
    pub fn rust_enum_decls(
        &self,
    ) -> impl Iterator<Item = (&Path, &FxHashMap<String, crate::project::EnumDecl>)> {
        self.rust_enums.iter().map(|(path, enums)| (path.as_path(), enums))
    }

    /// True when some indexed `mod foo;` declaration resolves to `path`.
    #[must_use]
    pub fn is_declared_rust_module(&self, path: &Path) -> bool {
        self.rust_mod_children.contains(self.canonical_key(path))
    }

    /// True when a `mod <name>;` declaration matched no indexed file.
    #[must_use]
    pub fn has_unresolved_rust_mod(&self, name: &str) -> bool {
        self.rust_unresolved_mod_names.contains(name)
    }

    /// True when an `include!` or a macro may declare the modules of `dir`.
    #[must_use]
    pub fn has_opaque_rust_mods_in(&self, dir: &Path) -> bool {
        self.rust_opaque_mod_dirs.contains(dir)
    }

    /// True when some indexed crate root sits under `dir`.
    #[must_use]
    pub fn indexes_rust_crate_root_under(&self, dir: &Path) -> bool {
        self.rust_crate_roots.iter().any(|root| root.starts_with(dir))
    }
}

/// Fixed-point propagation: when `barrel.ts` re-exports `{ X } from './impl'`,
/// any usage of `X` on barrel should count as a usage of `X` on impl. The same
/// holds for `export * from './impl'`: a usage of `X` on barrel flows to impl
/// when impl exports `X`, since the wildcard re-export is the only thing that
/// makes `import { X } from './barrel'` resolve.
fn propagate_reexports(
    exports: &FxHashMap<PathBuf, Vec<ExportedSymbol>>,
    reexport_targets: &FxHashMap<(PathBuf, String), PathBuf>,
    star_edges: &FxHashMap<PathBuf, Vec<PathBuf>>,
    symbol_usages: &mut FxHashMap<(PathBuf, String), Vec<Usage>>,
) {
    // Build re-export edges from the `export { X } from './m'` records directly:
    // link (barrel, exported_name) → (origin, origin_name). The origin file is
    // the resolved specifier in `reexport_targets`; the origin name is the
    // `local` side of `export { local as exported } from './m'` (so an alias
    // propagates to the ORIGINAL name in `./m`), or the exported name for the
    // plain `export { X } from './m'` form.
    //
    // Driving off the export records (not a matching import) is what lets a
    // re-export-in-place — `export { X } from './m'` with NO accompanying
    // `import { X } from './m'` statement — still propagate usage to `./m`. The
    // resolved origin already lives in `reexport_targets` regardless of whether
    // a sibling import exists.
    let mut reexport_edges: Vec<(PathBuf, String, PathBuf, String)> = Vec::new();
    for (barrel_path, exps) in exports {
        for exp in exps {
            if !matches!(exp.kind, ExportKind::ReExport) {
                continue;
            }
            let Some(origin) = reexport_targets.get(&(barrel_path.clone(), exp.name.clone()))
            else {
                continue;
            };
            let origin_name = exp.local_name.clone().unwrap_or_else(|| exp.name.clone());
            reexport_edges.push((
                barrel_path.clone(),
                exp.name.clone(),
                origin.clone(),
                origin_name,
            ));
        }
    }

    // Star re-export edges: for each `export * from './m'` on a barrel, a usage
    // of name `X` on the barrel is a usage of `X` on whichever module in the
    // star chain actually declares `X`. Walk the star-edge graph from each
    // barrel to its terminal modules, then link (barrel, X) → (terminal, X) for
    // every runtime name the terminal exports. Following the chain to the
    // declaring file (rather than each intermediate barrel) lets a single edge
    // cover nested `export *` barrels without those intermediates needing the
    // name in their own export list.
    for barrel_path in star_edges.keys() {
        for (name, terminal) in star_reexported_names(barrel_path, star_edges, exports) {
            reexport_edges.push((barrel_path.clone(), name.clone(), terminal, name));
        }
    }

    // Fixed-point: propagate usages through re-export chains.
    let mut changed = true;
    let mut iterations = 0;
    while changed && iterations < 20 {
        changed = false;
        iterations += 1;
        for (barrel, barrel_name, origin, origin_name) in &reexport_edges {
            let barrel_usages = symbol_usages
                .get(&(barrel.clone(), barrel_name.clone()))
                .cloned()
                .unwrap_or_default();
            if barrel_usages.is_empty() {
                continue;
            }
            let origin_usages = symbol_usages
                .entry((origin.clone(), origin_name.clone()))
                .or_default();
            for usage in &barrel_usages {
                if !origin_usages
                    .iter()
                    .any(|u| u.importer == usage.importer && u.line == usage.line)
                {
                    origin_usages.push(usage.clone());
                    changed = true;
                }
            }
        }
    }
}

/// Runtime export names made available on `barrel` through its `export * from`
/// chain, paired with the module that actually declares each name. Walks
/// `star_edges` breadth-first from `barrel`; at each visited module it records
/// the module's own non-star exports (a name closer to the barrel in the chain
/// shadows a deeper one, matching JS `export *` resolution) and follows that
/// module's further star edges. Type-only exports are skipped — they leave no
/// runtime symbol for `dead-export` to reason about.
fn star_reexported_names(
    barrel: &Path,
    star_edges: &FxHashMap<PathBuf, Vec<PathBuf>>,
    exports: &FxHashMap<PathBuf, Vec<ExportedSymbol>>,
) -> Vec<(String, PathBuf)> {
    let mut resolved: FxHashMap<String, PathBuf> = FxHashMap::default();
    let mut visited: FxHashSet<PathBuf> = FxHashSet::default();
    let mut queue: std::collections::VecDeque<PathBuf> = star_edges
        .get(barrel)
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    while let Some(module) = queue.pop_front() {
        if !visited.insert(module.clone()) {
            continue;
        }
        for exp in exports.get(&module).map_or(&[][..], Vec::as_slice) {
            if matches!(exp.kind, ExportKind::StarReExport) {
                continue;
            }
            resolved
                .entry(exp.name.clone())
                .or_insert_with(|| module.clone());
        }
        if let Some(next) = star_edges.get(&module) {
            for src in next {
                if !visited.contains(src) {
                    queue.push_back(src.clone());
                }
            }
        }
    }
    resolved.into_iter().collect()
}

/// Expand `namespace_imported` across `export *` re-export edges. When a barrel
/// is namespace-imported (`import * as ns from <barrel>`), the barrel's whole
/// namespace is reachable as `ns.*`, including every module it re-exports via
/// `export * from './m'`; so each such origin module's entire export surface is
/// live too. Walks `star_edges` from every already-namespace-imported path,
/// transitively through nested `export *` barrels, bounding cyclic chains with a
/// visited set. Only `export *` edges are followed — a by-name `export { X }
/// from './m'` surfaces just `X`, not the origin's other exports, so it must not
/// mark the whole origin namespace-imported.
fn propagate_namespace_imports_through_star_edges(
    namespace_imported: &mut FxHashSet<PathBuf>,
    star_edges: &FxHashMap<PathBuf, Vec<PathBuf>>,
) {
    let mut visited: FxHashSet<PathBuf> = FxHashSet::default();
    let mut queue: std::collections::VecDeque<PathBuf> = namespace_imported
        .iter()
        .filter_map(|barrel| star_edges.get(barrel))
        .flatten()
        .cloned()
        .collect();
    while let Some(module) = queue.pop_front() {
        if !visited.insert(module.clone()) {
            continue;
        }
        namespace_imported.insert(module.clone());
        if let Some(next) = star_edges.get(&module) {
            for src in next {
                if !visited.contains(src) {
                    queue.push_back(src.clone());
                }
            }
        }
    }
}

/// Extract bare specifier → package name mapping from all imports.
/// `@scope/pkg/path` → `@scope/pkg`, `lodash/fp` → `lodash`.
fn collect_bare_specifiers(
    imports: &FxHashMap<PathBuf, Vec<ImportedSymbol>>,
) -> FxHashMap<String, BareSpecifierInfo> {
    let mut result: FxHashMap<String, BareSpecifierInfo> = FxHashMap::default();
    for (file, imps) in imports {
        // Rust external crates that weren't resolved by RustModuleGraph are
        // not npm packages — skip them so the npm-manifest rules that read this
        // map (`unused-dependency`, `type-only-dependency`) never see them.
        if file.extension().is_some_and(|e| e == "rs") {
            continue;
        }
        for imp in imps {
            // Skip imports resolved to a local file and any specifier that is
            // not a bare package name (relative/absolute paths, URL imports).
            // `extract_package_name` splits on `/`, so a URL like
            // `https://cdn/pkg.js` would otherwise key this map under the bogus
            // package `https:`. Consumers match these keys against declared
            // dependency names, so every key must be a name a `package.json`
            // could carry.
            if imp.source_path.is_some() || !is_bare_specifier(&imp.specifier) {
                continue;
            }
            let pkg = extract_package_name(&imp.specifier);
            if pkg.is_empty() || is_builtin_module(&pkg) {
                continue;
            }
            let entry = result
                .entry(pkg)
                .or_insert(BareSpecifierInfo { type_only: true });
            if !imp.is_type_only {
                entry.type_only = false;
            }
        }
    }
    result
}

/// `@scope/pkg/deep/path` → `@scope/pkg`, `lodash/fp` → `lodash`.
fn extract_package_name(specifier: &str) -> String {
    if specifier.starts_with('@') {
        let parts: Vec<&str> = specifier.splitn(3, '/').collect();
        if parts.len() >= 2 && !parts[1].is_empty() {
            return format!("{}/{}", parts[0], parts[1]);
        }
        return String::new();
    }
    specifier.split('/').next().unwrap_or("").to_string()
}

fn is_builtin_module(name: &str) -> bool {
    // Cloudflare Workers runtime modules live under the `cloudflare:` protocol
    // namespace (e.g. `cloudflare:workers`, `cloudflare:sockets`). They are
    // runtime-provided built-ins, never npm packages, so the submodule name is
    // not enumerated.
    if name.starts_with("cloudflare:") {
        return true;
    }
    // Node.js built-in modules — bare imports that aren't npm packages.
    let name = name.strip_prefix("node:").unwrap_or(name);
    matches!(
        name,
        "assert"
            | "async_hooks"
            | "buffer"
            | "child_process"
            | "cluster"
            | "console"
            | "constants"
            | "crypto"
            | "dgram"
            | "diagnostics_channel"
            | "dns"
            | "domain"
            | "events"
            | "fs"
            | "http"
            | "http2"
            | "https"
            | "inspector"
            | "module"
            | "net"
            | "os"
            | "path"
            | "perf_hooks"
            | "process"
            | "punycode"
            | "querystring"
            | "readline"
            | "repl"
            | "stream"
            | "string_decoder"
            | "sys"
            | "test"
            | "timers"
            | "tls"
            | "trace_events"
            | "tty"
            | "url"
            | "util"
            | "v8"
            | "vm"
            | "wasi"
            | "worker_threads"
            | "zlib"
    )
}

fn is_indexable(lang: Language) -> bool {
    matches!(
        lang,
        Language::TypeScript
            | Language::Tsx
            | Language::JavaScript
            | Language::Rust
            | Language::Vue
            | Language::Markdown
            | Language::Html
    )
}

/// Iterative Tarjan SCC — returns only components with 2+ members (cycles).
///
/// Two edge classes are dropped from the graph entirely. `import type` edges
/// emit no JS, so they never load their source. Dynamic `import()` edges are
/// deferred, code-split loads that do not evaluate their target at the
/// importer's module-evaluation time, so they cannot form an initialization
/// cycle. The remaining value edges are kept, but each is tagged
/// `is_runtime_value`: `false` when the binding is referenced only in type
/// positions and/or deferred bodies (e.g. ORM bidirectional relations through
/// lazy `() => Entity` decorator thunks), `true` otherwise. A detected cycle is
/// reported only if at least one edge among its
/// members is a runtime-value edge; a cycle whose every edge is deferred-only
/// carries no module-evaluation hazard and is suppressed.
fn compute_cycles(imports: &FxHashMap<PathBuf, Vec<ImportedSymbol>>) -> Vec<Vec<PathBuf>> {
    let mut adj: FxHashMap<&Path, Vec<&Path>> = FxHashMap::default();
    let mut all_nodes: FxHashSet<&Path> = FxHashSet::default();
    // Edges (importer → source) that read a value at module-evaluation time. A
    // cycle survives suppression only if it contains one of these.
    let mut runtime_edges: FxHashSet<(&Path, &Path)> = FxHashSet::default();
    for (file, imps) in imports {
        all_nodes.insert(file.as_path());
        for imp in imps {
            if imp.is_type_only {
                continue;
            }
            // A dynamic `import()` is a deferred, code-split load that does not
            // evaluate its target at module-evaluation time, so it cannot form
            // an initialization cycle. Skip it here, like an `import type` edge;
            // the edge still exists in the index for other consumers.
            if imp.is_dynamic {
                continue;
            }
            if let Some(src) = &imp.source_path {
                adj.entry(file.as_path()).or_default().push(src.as_path());
                all_nodes.insert(src.as_path());
                if imp.is_runtime_value {
                    runtime_edges.insert((file.as_path(), src.as_path()));
                }
            }
        }
    }

    let mut index_counter: u32 = 0;
    let mut indices: FxHashMap<&Path, u32> = FxHashMap::default();
    let mut lowlinks: FxHashMap<&Path, u32> = FxHashMap::default();
    let mut on_stack: FxHashSet<&Path> = FxHashSet::default();
    let mut stack: Vec<&Path> = Vec::new();
    let mut result: Vec<Vec<PathBuf>> = Vec::new();

    for &root in &all_nodes {
        if indices.contains_key(root) {
            continue;
        }

        indices.insert(root, index_counter);
        lowlinks.insert(root, index_counter);
        index_counter += 1;
        on_stack.insert(root);
        stack.push(root);

        let mut dfs: Vec<(&Path, usize)> = vec![(root, 0)];

        while let Some(&(v, i)) = dfs.last() {
            let neighbors = adj.get(v).map_or(&[][..], Vec::as_slice);
            if i < neighbors.len() {
                let w = neighbors[i];
                dfs.last_mut().unwrap().1 = i + 1;
                if !indices.contains_key(w) {
                    indices.insert(w, index_counter);
                    lowlinks.insert(w, index_counter);
                    index_counter += 1;
                    on_stack.insert(w);
                    stack.push(w);
                    dfs.push((w, 0));
                } else if on_stack.contains(w) {
                    let cur = lowlinks[v];
                    let w_idx = indices[w];
                    lowlinks.insert(v, cur.min(w_idx));
                }
            } else {
                if lowlinks[v] == indices[v] {
                    let mut scc = Vec::new();
                    loop {
                        let w = stack.pop().expect("tarjan stack non-empty at scc root");
                        on_stack.remove(w);
                        scc.push(w.to_path_buf());
                        if w == v {
                            break;
                        }
                    }
                    if scc.len() > 1 && scc_has_runtime_edge(&scc, &adj, &runtime_edges) {
                        result.push(scc);
                    }
                }
                let v_low = lowlinks[v];
                dfs.pop();
                if let Some(&(parent, _)) = dfs.last() {
                    let p_low = lowlinks[parent];
                    lowlinks.insert(parent, p_low.min(v_low));
                }
            }
        }
    }

    result
}

/// True when at least one edge internal to `scc` (both endpoints are members)
/// is a runtime-value edge. A cycle with no such edge is formed entirely by
/// deferred-only / type-position imports and carries no initialization hazard.
fn scc_has_runtime_edge(
    scc: &[PathBuf],
    adj: &FxHashMap<&Path, Vec<&Path>>,
    runtime_edges: &FxHashSet<(&Path, &Path)>,
) -> bool {
    let members: FxHashSet<&Path> = scc.iter().map(PathBuf::as_path).collect();
    for &from in &members {
        let Some(neighbors) = adj.get(from) else {
            continue;
        };
        for &to in neighbors {
            if members.contains(to) && runtime_edges.contains(&(from, to)) {
                return true;
            }
        }
    }
    false
}

/// Which DOM tree-mutation method names a file (or, once unioned, the whole
/// project) declares as class methods. A project-defined `appendChild` /
/// `removeChild` marks a custom tree type (HTML/XML AST, vdom, scene graph, …)
/// whose nodes are mutated via `parent.appendChild(child)` /
/// `parent.removeChild(child)` rather than the DOM `Node` API. The matching
/// `prefer-dom-node-append` / `prefer-dom-node-remove` rule must then stay
/// silent across the project, because the DOM-only replacement
/// (`parent.append()` / `child.remove()`) does not exist on the custom type and
/// would throw at runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct DomTreeMethods {
    append_child: bool,
    remove_child: bool,
}

impl DomTreeMethods {
    /// Record a class-method name, ignoring any name outside the tracked set.
    fn record(&mut self, name: &str) {
        match name {
            "appendChild" => self.append_child = true,
            "removeChild" => self.remove_child = true,
            _ => {}
        }
    }

    /// Fold another file's findings into this set.
    fn merge(&mut self, other: Self) {
        self.append_child |= other.append_child;
        self.remove_child |= other.remove_child;
    }

    /// `true` when `name` (one of the tracked DOM tree-mutation methods) is
    /// declared. An untracked name would silently disable the caller's guard, so
    /// it is a caller bug rather than a legitimate lookup.
    fn contains(self, name: &str) -> bool {
        match name {
            "appendChild" => self.append_child,
            "removeChild" => self.remove_child,
            other => {
                debug_assert!(false, "untracked DOM tree method: {other}");
                false
            }
        }
    }
}

/// One Vite glob-import pattern captured from an `import.meta.glob` /
/// `import.meta.globEager` call site.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct GlobImport {
    /// The raw pattern string, resolved against the calling file's directory.
    pattern: String,
    /// 1-based line of the call site.
    line: usize,
    /// `true` when Vite expands the call into static namespace imports evaluated
    /// with the calling module — `import.meta.glob(pattern, { eager: true })` or
    /// `import.meta.globEager(pattern)`. `false` — Vite's default — expands the
    /// call into a map of `() => import(…)` thunks: deferred, code-split loads
    /// that only evaluate their target when a thunk is called.
    is_eager: bool,
}

/// Raw per-file extract before cross-file resolution.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct FileExtract {
    exports: Vec<ExportedSymbol>,
    imports: Vec<ImportedSymbol>,
    /// Raw call/new sites keyed by the local identifier at the call site.
    /// Cross-file linkage (local → exported name + source path) happens in
    /// `ImportIndex::build` using the file's import list.
    calls: Vec<LocalCall>,
    /// Relative directory prefixes of template-literal dynamic imports
    /// (`import(\`./locales/${lang}\`)` → `./locales`). The runtime path is
    /// computed, so it cannot resolve to one file; resolution treats the whole
    /// directory as referenced. Resolved to absolute dirs in `ImportIndex::build`.
    dynamic_dirs: Vec<String>,
    /// Raw `import.meta.glob` / `import.meta.globEager` patterns (Vite's
    /// build-time glob import) with the eagerness read from each call site. Vite
    /// imports every project module whose path matches the pattern — resolved
    /// against this file's directory — and exposes each as a namespace, so
    /// `ImportIndex::build` turns every matched file into a namespace-import
    /// edge (all its exports live). Empty for Rust.
    glob_imports: Vec<GlobImport>,
    /// Rust-only: names of file-backed submodules declared by this file via
    /// `mod foo;` (both `pub mod` and private `mod`). A `mod foo;` pulls
    /// `foo.rs` / `foo/mod.rs` into the crate's compilation but is not a `use`
    /// import, so reachability needs these to follow the module tree from a
    /// crate root down to `mod.rs` and submodule files.
    mod_decls: Vec<ModDecl>,
    /// Rust-only: an item-level `include!`, or a macro whose body declares a
    /// `mod`, may load modules `mod_decls` cannot list.
    declares_opaque_mods: bool,
    /// TypeScript module augmentations declared in this file: each
    /// `declare module '<specifier>' { … }` block paired with the member names
    /// it adds to the augmented module's namespace. The augmented members
    /// (interfaces/types/consts/functions, with or without an `export` keyword)
    /// merge into the target module's exports at compile time, so a named import
    /// of one of them resolves even though the target file's own source never
    /// declares it. Resolved to the augmented file in `ImportIndex::build`.
    module_augmentations: Vec<ModuleAugmentation>,
    /// The DOM tree-mutation method names this file declares as class methods.
    /// See [`DomTreeMethods`].
    dom_tree_methods: DomTreeMethods,
    /// `true` when this file opens with a `"use client"` directive. Seeds the
    /// Next.js client-graph traversal in [`ImportIndex::build`]: every module a
    /// client file reaches through import / re-export edges runs on the client.
    has_use_client: bool,
    /// Rust-only: the enums this file declares, by name (see
    /// [`crate::project::collect_enum_decls`]). Empty for every other language.
    rust_enums: FxHashMap<String, crate::project::EnumDecl>,
}

/// A `declare module '<specifier>' { … }` augmentation declared in a file.
/// `specifier` is the raw module specifier being augmented (resolved against the
/// declaring file later); `members` are the names the block adds to that
/// module's namespace.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ModuleAugmentation {
    specifier: String,
    members: Vec<String>,
}

/// A `new X(...)` / `X(...)` site captured during per-file extract. The
/// `local_name` is the identifier as written in this file; it is linked to an
/// exporting file + exported name later via the import list.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct LocalCall {
    local_name: String,
    line: usize,
    column: usize,
    byte_offset: usize,
    byte_len: usize,
    kind: CallKind,
    args: Vec<Option<String>>,
}

/// Grow the Next.js client graph from the `"use client"` `seeds` over the
/// forward import (`imports` — each `source_path`) and re-export (`reexport_edges`)
/// edges. In the App Router, `"use client"` marks a boundary: every module a
/// client file reaches runs on the client without repeating the directive, so
/// the whole forward closure of the seeds is client code. Returns that closure,
/// including the seeds themselves. The `reachable` set doubles as the visited
/// set, so each file is expanded at most once and import cycles terminate. When
/// `seeds` is empty the traversal returns immediately with an empty set — the
/// common case for projects with no client components.
fn compute_client_reachable(
    seeds: &FxHashSet<PathBuf>,
    imports: &FxHashMap<PathBuf, Vec<ImportedSymbol>>,
    reexport_edges: &FxHashMap<PathBuf, Vec<PathBuf>>,
) -> FxHashSet<PathBuf> {
    let mut reachable: FxHashSet<PathBuf> = FxHashSet::default();
    let mut stack: Vec<PathBuf> = Vec::new();
    for seed in seeds {
        if reachable.insert(seed.clone()) {
            stack.push(seed.clone());
        }
    }
    while let Some(file) = stack.pop() {
        if let Some(imps) = imports.get(&file) {
            for imp in imps {
                if let Some(src) = &imp.source_path
                    && reachable.insert(src.clone())
                {
                    stack.push(src.clone());
                }
            }
        }
        if let Some(targets) = reexport_edges.get(&file) {
            for target in targets {
                if reachable.insert(target.clone()) {
                    stack.push(target.clone());
                }
            }
        }
    }
    reachable
}

/// The index pass: every indexable file's extract, fed by
/// `cross_file_cache::prepass` and cached per file under a `CacheDir`.
pub struct IndexPass<'f> {
    per_file: PerFile<'f, Option<FileExtract>>,
}

impl<'f> IndexPass<'f> {
    /// An extract reads only the file's name and source, so the pass has no
    /// config key.
    #[must_use]
    pub fn new(files: &[&'f SourceFile], cache_dir: Option<&CacheDir>) -> Self {
        let files: Vec<&SourceFile> = files
            .iter()
            .copied()
            .filter(|f| is_indexable(f.language))
            .collect();
        Self {
            per_file: PerFile::new(files, cache_dir, "import-index", ()),
        }
    }

    /// Build the index. A file missing from `canonical` keys on its spelled
    /// path; an unreadable or unparsable file is left out.
    #[must_use]
    pub fn finish(self, canonical: &CanonicalPaths) -> ImportIndex {
        let files = self.per_file.files().to_vec();
        let per_file_raw: Vec<(PathBuf, PathBuf, FileExtract)> = files
            .into_iter()
            .zip(self.per_file.finish())
            .filter_map(|(file, (_source, extract))| {
                let extract = extract?;
                let canon = canonical
                    .get(&file.path)
                    .cloned()
                    .unwrap_or_else(|| file.path.clone());
                Some((file.path.clone(), canon, extract))
            })
            .collect();
        ImportIndex::build_from_extracts(per_file_raw)
    }
}

impl Consumer for IndexPass<'_> {
    fn files(&self) -> &[&SourceFile] {
        self.per_file.files()
    }

    fn visit(&self, pos: usize, file: &mut FileVisit<'_>) {
        self.per_file.visit(pos, file, extract_for);
    }
}

fn extract_for(file: &SourceFile, shared: &mut SharedParse<'_>) -> Option<FileExtract> {
    let source = shared.source();
    if matches!(file.language, Language::Rust) {
        let tree = shared.tree()?;
        let (exports, imports, mod_decls, declares_opaque_mods) =
            extract_rust(tree, source.as_bytes());
        let rust_enums = if crate::project::source_declares_enum(source) {
            crate::project::collect_enum_decls(tree.root_node(), source.as_bytes())
        } else {
            FxHashMap::default()
        };
        // Cross-file call-site tracking is TS-only for now.
        return Some(FileExtract {
            exports,
            imports,
            calls: Vec::new(),
            dynamic_dirs: Vec::new(),
            glob_imports: Vec::new(),
            mod_decls,
            declares_opaque_mods,
            module_augmentations: Vec::new(),
            dom_tree_methods: DomTreeMethods::default(),
            has_use_client: false,
            rust_enums,
        });
    }
    if matches!(file.language, Language::Vue) {
        return extract_vue(shared);
    }
    if matches!(file.language, Language::Markdown) {
        return extract_markdown(source);
    }
    if matches!(file.language, Language::Html) {
        return extract_html(source);
    }
    if !matches!(
        file.language,
        Language::Tsx | Language::TypeScript | Language::JavaScript
    ) {
        return None;
    }

    // Extract imports/exports/calls from oxc's AST — the same fast parser the
    // engine already uses — instead of a second, slower tree-sitter parse.
    // Wrapped in `catch_unwind` because the oxc parser can panic on
    // pathological input; a failed parse drops the file from the index, the
    // same outcome a tree-sitter parse failure produced.
    let mut extract = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        extract_ts_oxc(source, &file.path)
    }))
    .ok()
    .flatten()?;

    // Cheap byte-scan of the leading directives on the source already in hand —
    // no extra read, no extra parse. Marks this file as a Next.js client-graph
    // seed so `ImportIndex::build` can propagate the `"use client"` boundary to
    // the modules it imports.
    extract.has_use_client = crate::rules::file_ctx::scan_directives(source).use_client;
    Some(extract)
}

fn extract_vue(shared: &mut SharedParse<'_>) -> Option<FileExtract> {
    let source = shared.source();
    let blocks = crate::rules::vue_sfc::extract_scripts(shared.tree()?, source);
    let parser = shared.parser();

    let ts_grammar: tree_sitter::Language = tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into();
    let tsx_grammar: tree_sitter::Language = tree_sitter_typescript::LANGUAGE_TSX.into();
    let mut exports = Vec::new();
    let mut imports = Vec::new();
    let mut calls = Vec::new();
    let mut dynamic_dirs = Vec::new();
    let mut glob_imports = Vec::new();
    let mut has_setup = false;

    for block in &blocks {
        if block.is_setup {
            has_setup = true;
        }
        // A `lang="tsx"`/`lang="jsx"` block embeds JSX the plain TypeScript
        // grammar can't parse (it yields an error tree that drops the block's
        // `import_statement` nodes). Parse those with the TSX grammar (a JSX
        // superset) so their imports register; plain `ts`/no-lang blocks stay
        // on the TypeScript grammar.
        let grammar = match block.lang {
            Some("tsx" | "jsx") => &tsx_grammar,
            _ => &ts_grammar,
        };
        parser.set_language(grammar).ok()?;
        let Some(tree) = parser.parse(block.text.as_bytes(), None) else {
            continue;
        };
        let row_offset = block.start_row;
        let source_bytes = block.text.as_bytes();
        let imp_start = imports.len();
        let exp_start = exports.len();
        let call_start = calls.len();
        let glob_start = glob_imports.len();
        walk_tree(&tree, |node| match node.kind() {
            "import_statement" => extract_import(node, source_bytes, &mut imports),
            "export_statement" => extract_export(node, source_bytes, &mut exports),
            "new_expression" => {
                extract_call(node, source_bytes, CallKind::New, &mut calls);
            }
            "call_expression" => {
                if node
                    .child_by_field_name("function")
                    .is_some_and(|c| c.kind() == "import")
                {
                    extract_dynamic_import(node, source_bytes, &mut imports, &mut dynamic_dirs);
                } else {
                    extract_require(node, source_bytes, &mut imports);
                    extract_call(node, source_bytes, CallKind::Call, &mut calls);
                    extract_glob_import(node, source_bytes, &mut glob_imports);
                }
            }
            _ => {}
        });
        for imp in &mut imports[imp_start..] {
            imp.line += row_offset;
        }
        for exp in &mut exports[exp_start..] {
            exp.line += row_offset;
        }
        for call in &mut calls[call_start..] {
            call.line += row_offset;
        }
        for glob in &mut glob_imports[glob_start..] {
            glob.line += row_offset;
        }
    }

    // Every Vue SFC implicitly has a default export (the component).
    if has_setup || !exports.iter().any(|e| e.kind == ExportKind::Default) {
        exports.push(ExportedSymbol {
            name: "default".to_string(),
            kind: ExportKind::Default,
            line: 1,
            reexport_source: None,
            params: Vec::new(),
            is_type_only: false,
            local_name: None,
            is_primitive_literal: false,
            is_vue_ref_factory: false,
            is_pinia_store_factory: false,
            is_vue_reactive_object: false,
            bound_positional_params: None,
            callable_member_bounds: Vec::new(),
            is_string_literal_const: false,
        });
    }

    Some(FileExtract {
        exports,
        imports,
        calls,
        dynamic_dirs,
        glob_imports,
        mod_decls: Vec::new(),
        declares_opaque_mods: false,
        module_augmentations: Vec::new(),
        dom_tree_methods: DomTreeMethods::default(),
        has_use_client: false,
        rust_enums: FxHashMap::default(),
    })
}

/// Extract the cross-file references a Markdown / MDX file makes.
///
/// Two reference kinds are collected:
/// - ESM `import … from '…'` statements. MDX (and MDX-flavored Markdown
///   processed by Docusaurus / Nextra) uses standard ESM imports, so a
///   component consumed only from a docs page is a real cross-file usage.
///   Markdown is not valid JS, so the whole file is never handed to the parser:
///   import-statement line spans are isolated (skipping fenced code blocks and
///   prose), every other line is blanked to a newline to preserve line numbers,
///   and the resulting import-only program is parsed by oxc — reusing the exact
///   import-clause logic as TS/JS imports.
/// - Doc-framework source includes: `<code src="…">` (Rspress/Dumi demo embeds)
///   and VitePress `<<< @/…` snippet includes. These dynamically load a source
///   file at build time without any TS `import`, so the referenced file is
///   consumed as a whole module. Each is emitted as a namespace-import edge so
///   every export of the referenced file is treated as live.
///
/// Only import edges are produced; a Markdown file declares no exports.
fn extract_markdown(source: &str) -> Option<FileExtract> {
    let mut imports = Vec::new();

    let import_only = blank_non_import_lines(source);
    if import_only.contains("import") {
        let esm = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            extract_imports_from_module(&import_only)
        }))
        .ok()
        .unwrap_or_default();
        imports.extend(esm);
    }

    imports.extend(extract_doc_includes(source));

    Some(FileExtract {
        imports,
        ..FileExtract::default()
    })
}

/// Collect doc-framework source includes from a Markdown / MDX file as
/// namespace-import edges.
///
/// Documentation frameworks load a demo/snippet source file at build time
/// through a directive instead of a TS `import`, so the referenced file is
/// consumed as a whole module even though no `import` statement names it. Two
/// directives are recognised:
/// - `<code src="…">` (and `<demo src="…">`) — Rspress/Dumi-style demo embeds.
///   The `src` value may be a directory (resolved to its `index.*`), so the path
///   resolver's `index` probing handles the directory form.
/// - `<<< @/path/to/file` — VitePress region/snippet includes (the path may
///   carry a `#region` / `{ts}` suffix, dropped here).
///
/// Each include becomes a `Namespace` import edge: the framework renders the
/// whole module, so every export is live (matching `dead-export`'s treatment of
/// `import * as ns`). The specifier is resolved against the importer during the
/// build's resolve pass like any other import.
fn extract_doc_includes(source: &str) -> Vec<ImportedSymbol> {
    let mut out = Vec::new();
    let mut push = |specifier: String, line: usize| {
        if specifier.is_empty() {
            return;
        }
        out.push(ImportedSymbol {
            local_name: String::new(),
            imported_name: String::new(),
            kind: ImportKind::Namespace,
            specifier,
            source_path: None,
            line,
            is_type_only: false,
            is_runtime_value: true,
            is_dynamic: false,
        });
    };

    // Skip fenced code blocks: framework docs frequently show these very
    // directives as examples inside a ``` fence, and those are illustrations,
    // not real includes — mirroring the ESM import path's fence handling.
    let mut in_fence = false;
    for (idx, line) in source.lines().enumerate() {
        let line_no = idx + 1;
        if is_code_fence(line.trim_start()) {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        for spec in code_src_specifiers(line) {
            push(spec, line_no);
        }
        if let Some(spec) = vitepress_snippet_specifier(line) {
            push(spec, line_no);
        }
    }
    out
}

/// Extract every `src="…"` / `src='…'` value from a `<code …>` / `<demo …>` tag
/// on `line`. A line may carry several tags, so all matches are returned.
fn code_src_specifiers(line: &str) -> Vec<String> {
    let mut specs = Vec::new();
    let mut rest = line;
    while let Some(tag_at) = next_doc_include_tag(rest) {
        let after_tag = &rest[tag_at..];
        if let Some(spec) = first_src_attr(after_tag) {
            specs.push(spec);
        }
        // Advance past this tag's `<` so the scan continues at any later tag and
        // a tag without a usable `src` does not loop forever.
        rest = &after_tag[1..];
    }
    specs
}

/// Byte offset in `s` of the next `<code` / `<demo` opening tag, if any.
fn next_doc_include_tag(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let after = &s[i + 1..];
            if after.starts_with("code") || after.starts_with("demo") {
                // Require the tag name to be followed by whitespace or `>` so
                // `<codeblock>` / `<demoboard>` do not match.
                let name_len = 4; // "code" / "demo"
                if after[name_len..]
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace() || c == '>' || c == '/')
                {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

/// Parse the first `src="…"` (or `src='…'`) attribute value out of a tag that
/// starts at the beginning of `tag`. Returns the value, or `None` when the tag
/// has no `src` attribute before its closing `>`. The `src` must be a standalone
/// attribute name — the preceding character is `<` or whitespace — so
/// `data-src` / `src-lang` / `foosrc` do not match.
fn first_src_attr(tag: &str) -> Option<String> {
    let end = tag.find('>').unwrap_or(tag.len());
    let head = &tag[..end];

    let mut search_from = 0;
    while let Some(rel) = head[search_from..].find("src") {
        let attr_at = search_from + rel;
        search_from = attr_at + 3;
        // Reject `src` embedded in a longer attribute name (`data-src`,
        // `src-lang`): the char before it must be `<` or whitespace.
        let preceded_ok = head[..attr_at]
            .chars()
            .next_back()
            .is_none_or(|c| c == '<' || c.is_whitespace());
        if !preceded_ok {
            continue;
        }
        let Some(after) = head[attr_at + 3..].trim_start().strip_prefix('=') else {
            continue;
        };
        let after = after.trim_start();
        let Some(quote) = after.chars().next().filter(|&c| c == '"' || c == '\'') else {
            continue;
        };
        let value_start = quote.len_utf8();
        let Some(value_end_rel) = after[value_start..].find(quote) else {
            continue;
        };
        return Some(
            after[value_start..value_start + value_end_rel]
                .trim()
                .to_string(),
        );
    }
    None
}

/// Extract the file specifier from a VitePress snippet include line
/// (`<<< @/foo/bar.ts`). The path is the first whitespace-delimited token after
/// the `<<<` marker, stripped of any `#region` / `{1,3}` highlight suffix.
fn vitepress_snippet_specifier(line: &str) -> Option<String> {
    let rest = line.trim_start().strip_prefix("<<<")?.trim_start();
    let token = rest.split_whitespace().next()?;
    // Drop a `#region` anchor and a `{lineRange}` highlight suffix.
    let token = token.split(['#', '{']).next().unwrap_or(token);
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// Extract the local bundler entries an HTML document declares through its
/// `<script src="…">` tags.
///
/// Parcel and Vite (and plain-ESM pages) treat an HTML file as the application
/// entry (`parcel app/index.html`, Vite's `index.html`): the bundler follows the
/// document's `<script src="…">` tags into the module graph. The entry module is
/// (correctly) never `import`ed by any other module, so the import-graph BFS
/// cannot reach it — and cascades the whole app into "unreachable" — unless the
/// HTML `<script src>` edge is recorded. Each local `src` becomes a
/// `Namespace` import edge (the whole module is consumed, so every export is
/// live), resolved against the document's directory in `ImportIndex::build` like
/// any other import; seeding the HTML file as a `unused-file` entry point then
/// makes the entry module and its transitive imports reachable.
///
/// Only local script targets are recorded. A `src` is local when it starts with
/// `./` / `../` (document-relative) or a single `/` (bundler-root-absolute, e.g.
/// Vite's `/src/main.tsx`, resolved relative to the document's directory — the
/// conventional bundler root). External references (`http:`/`https:` URLs,
/// protocol-relative `//cdn…`, `data:` URIs) and bare npm specifiers (`react`)
/// are not project modules and are skipped. Non-script asset targets
/// (`./styles.css`) resolve to no indexed module and drop out during resolution.
///
/// Only import edges are produced; an HTML file declares no exports.
fn extract_html(source: &str) -> Option<FileExtract> {
    let imports: Vec<ImportedSymbol> = html_script_specifiers(source)
        .into_iter()
        .enumerate()
        .map(|(idx, specifier)| ImportedSymbol {
            local_name: String::new(),
            imported_name: String::new(),
            kind: ImportKind::Namespace,
            specifier,
            source_path: None,
            line: idx + 1,
            is_type_only: false,
            is_runtime_value: true,
            is_dynamic: false,
        })
        .collect();

    Some(FileExtract {
        imports,
        ..FileExtract::default()
    })
}

/// Collect the local `src` of every `<script src="…">` tag in an HTML document,
/// normalized to a relative specifier the path resolver understands. External
/// and bare targets are dropped (see [`local_script_specifier`]).
fn html_script_specifiers(source: &str) -> Vec<String> {
    let mut specs = Vec::new();
    let mut rest = source;
    while let Some(tag_at) = next_script_tag(rest) {
        let after_tag = &rest[tag_at..];
        if let Some(raw_src) = first_src_attr(after_tag)
            && let Some(spec) = local_script_specifier(&raw_src)
        {
            specs.push(spec);
        }
        // Advance past this tag's `<` so the scan continues at any later tag and a
        // tag without a usable `src` does not loop forever.
        rest = &after_tag[1..];
    }
    specs
}

/// Byte offset in `s` of the next `<script` opening tag, if any. The tag name
/// must be followed by whitespace, `>`, or `/` so `<scripting>` does not match.
fn next_script_tag(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let after = &s[i + 1..];
            if let Some(tail) = after.strip_prefix("script")
                && tail
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace() || c == '>' || c == '/')
            {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Normalize an HTML `<script src>` value to a relative specifier the path
/// resolver understands, or `None` when the target is not a local project
/// module.
///
/// - `./x` / `../x` — document-relative — kept verbatim.
/// - `/x` — bundler-root-absolute (Vite's `/src/main.tsx`) — rewritten to
///   `./x`, i.e. relative to the document's directory, which is the conventional
///   bundler root. When the document is not at the bundler root the rewrite
///   resolves to no indexed file and drops out harmlessly during resolution.
/// - Everything else — protocol-relative `//cdn…`, `http:`/`https:`/`data:`
///   URLs, and bare npm specifiers (`react`) — is external, not a project
///   module, and returns `None`.
fn local_script_specifier(src: &str) -> Option<String> {
    let src = src.trim();
    if src.is_empty() || src.starts_with("//") {
        return None;
    }
    if src.starts_with("./") || src.starts_with("../") {
        return Some(src.to_string());
    }
    if let Some(rooted) = src.strip_prefix('/') {
        return Some(format!("./{rooted}"));
    }
    None
}

/// Parse `source` as a JS module and return only its import edges. Shares the
/// oxc import-clause extraction used for real TS/JS files so named/default/
/// namespace/type-only/aliased imports are recorded identically.
fn extract_imports_from_module(source: &str) -> Vec<ImportedSymbol> {
    use oxc_allocator::Allocator;
    use oxc_ast::AstKind;
    use oxc_parser::Parser as OxcParser;
    use oxc_span::SourceType;

    let allocator = Allocator::default();
    let parse_ret = OxcParser::new(&allocator, source, SourceType::mjs()).parse();
    let semantic = oxc_semantic::SemanticBuilder::new()
        .build(&parse_ret.program)
        .semantic;

    let lines = oxc_line_starts(source);
    let mut imports = Vec::new();
    for node in semantic.nodes().iter() {
        if let AstKind::ImportDeclaration(import) = node.kind() {
            oxc_extract_import(&lines, import, &semantic, &mut imports);
        }
    }
    imports
}

/// Reduce a Markdown / MDX file to its ESM import statements, blanking every
/// other line to an empty line so import line numbers are preserved and the
/// result parses as JS. Lines inside fenced code blocks (```` ``` ```` / `~~~`)
/// are treated as prose. A statement starts at a line whose first non-blank
/// token is the `import` keyword and continues until the line that closes the
/// `from '…'` / bare `import '…'` specifier with a string quote — so multi-line
/// import clauses survive while inline `import` words in prose are dropped.
fn blank_non_import_lines(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut in_fence = false;
    let mut in_import = false;
    for line in source.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let trimmed = body.trim_start();

        if !in_import && is_code_fence(trimmed) {
            in_fence = !in_fence;
            out.push('\n');
            continue;
        }

        let keep = if in_import {
            true
        } else {
            !in_fence && starts_import_statement(trimmed)
        };

        if keep {
            out.push_str(body);
            in_import = !import_statement_complete(body);
        }
        out.push('\n');
    }
    out
}

/// True when `trimmed` opens or closes a fenced code block (```` ``` ```` or
/// `~~~`, optionally with an info string).
fn is_code_fence(trimmed: &str) -> bool {
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

/// True when `trimmed` begins with the `import` keyword as a statement — the
/// next character is whitespace or one of the clause openers `{ * ' " (`. This
/// rejects identifiers like `imported` and prose sentences containing `import`
/// mid-line (those never begin the line with the bare keyword).
fn starts_import_statement(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("import") else {
        return false;
    };
    match rest.chars().next() {
        None => true,
        Some(c) => c.is_whitespace() || matches!(c, '{' | '*' | '\'' | '"' | '('),
    }
}

/// True when an import statement that began on a prior line is closed on `body`
/// — i.e. the line contains a string-quote terminator for the specifier. A
/// single-line `import … from '…'` is complete on its own line; a multi-line
/// clause stays open until the closing line carries the quoted specifier.
fn import_statement_complete(body: &str) -> bool {
    body.contains('\'') || body.contains('"') || body.contains('`')
}

/// Capture a `new_expression` / `call_expression` when its callee is a bare
/// identifier. Member-access calls (`foo.bar()`, `ns.Foo()`) and computed
/// callees are skipped — this index only tracks direct references to imported
/// names, not property access on namespaces.
fn extract_call(node: Node, source: &[u8], kind: CallKind, out: &mut Vec<LocalCall>) {
    let field = match kind {
        CallKind::New => "constructor",
        CallKind::Call => "function",
    };
    let Some(callee) = node.child_by_field_name(field) else {
        return;
    };
    if callee.kind() != "identifier" {
        return;
    }
    let Ok(name) = callee.utf8_text(source) else {
        return;
    };
    let pos = node.start_position();
    let range = node.byte_range();

    // Extract argument names (None for non-identifier arguments)
    let mut args = Vec::new();
    if let Some(args_node) = node.child_by_field_name("arguments") {
        let mut cursor = args_node.walk();
        for child in args_node.named_children(&mut cursor) {
            if child.kind() == "identifier" {
                args.push(child.utf8_text(source).ok().map(String::from));
            } else {
                args.push(None);
            }
        }
    }

    out.push(LocalCall {
        local_name: name.to_string(),
        line: pos.row + 1,
        column: pos.column + 1,
        byte_offset: range.start,
        byte_len: range.len(),
        kind,
        args,
    });
}

fn extract_import(node: Node, source: &[u8], out: &mut Vec<ImportedSymbol>) {
    let Some(specifier) = find_specifier_string(node, source) else {
        return;
    };
    let line = node.start_position().row + 1;

    // `import type { X }` — statement-level type-only: the second child
    // (index 1, right after `import`) is the `type` keyword.
    let stmt_type_only = node.child(1).is_some_and(|c| c.kind() == "type");

    // Find the import clause child — if absent, it's a side-effect import.
    let clause = node
        .named_children(&mut node.walk())
        .find(|c| c.kind() == "import_clause");
    let Some(clause) = clause else {
        out.push(ImportedSymbol {
            local_name: String::new(),
            imported_name: String::new(),
            kind: ImportKind::SideEffect,
            specifier,
            source_path: None,
            line,
            is_type_only: false,
            is_runtime_value: true,
            is_dynamic: false,
        });
        return;
    };

    let mut cursor = clause.walk();
    for child in clause.named_children(&mut cursor) {
        match child.kind() {
            "identifier" => {
                // `import foo from '…'`
                let name = text_of(child, source);
                out.push(ImportedSymbol {
                    local_name: name.clone(),
                    imported_name: "default".into(),
                    kind: ImportKind::Default,
                    specifier: specifier.clone(),
                    source_path: None,
                    line,
                    is_type_only: stmt_type_only,
                    is_runtime_value: true,
                    is_dynamic: false,
                });
            }
            "namespace_import" => {
                // `import * as foo from '…'` — single identifier child.
                if let Some(id) = child
                    .named_children(&mut child.walk())
                    .find(|c| c.kind() == "identifier")
                {
                    let name = text_of(id, source);
                    out.push(ImportedSymbol {
                        local_name: name,
                        imported_name: "*".into(),
                        kind: ImportKind::Namespace,
                        specifier: specifier.clone(),
                        source_path: None,
                        line,
                        is_type_only: stmt_type_only,
                        is_runtime_value: true,
                        is_dynamic: false,
                    });
                }
            }
            "named_imports" => {
                let mut nested = child.walk();
                for spec in child.named_children(&mut nested) {
                    if spec.kind() != "import_specifier" {
                        continue;
                    }
                    // Per-specifier `type`: `import { type X }`.
                    let spec_type_only = stmt_type_only
                        || spec.children(&mut spec.walk()).any(|c| c.kind() == "type");
                    let (imported, local) = import_specifier_names(spec, source);
                    out.push(ImportedSymbol {
                        local_name: local,
                        imported_name: imported,
                        kind: ImportKind::Named,
                        specifier: specifier.clone(),
                        source_path: None,
                        line,
                        is_type_only: spec_type_only,
                        is_runtime_value: true,
                        is_dynamic: false,
                    });
                }
            }
            _ => {}
        }
    }
}

/// Capture `import('./foo')` as a namespace-style import edge.
fn extract_dynamic_import(
    node: Node,
    source: &[u8],
    out: &mut Vec<ImportedSymbol>,
    dyn_dirs: &mut Vec<String>,
) {
    let Some(args) = node.child_by_field_name("arguments") else {
        return;
    };
    let mut cursor = args.walk();
    let Some(first_arg) = args.named_children(&mut cursor).next() else {
        return;
    };
    // `import(\`./locales/${lang}\`)` — the path is computed at runtime, so it
    // names a directory rather than one file. Record the static directory prefix.
    if first_arg.kind() == "template_string" {
        let has_substitution = first_arg
            .children(&mut first_arg.walk())
            .any(|c| c.kind() == "template_substitution");
        if has_substitution {
            let raw = text_of(first_arg, source);
            let inner = raw.trim_start_matches('`');
            let static_prefix = inner.split("${").next().unwrap_or("");
            if let Some(dir) = template_static_dir(static_prefix) {
                dyn_dirs.push(dir);
            }
        }
        return;
    }
    if first_arg.kind() != "string" {
        return;
    }
    let raw = text_of(first_arg, source);
    let specifier = raw.trim_matches(|c| c == '\'' || c == '"' || c == '`');
    if specifier.is_empty() {
        return;
    }
    out.push(ImportedSymbol {
        local_name: String::new(),
        imported_name: "*".into(),
        kind: ImportKind::Namespace,
        specifier: specifier.to_string(),
        source_path: None,
        line: node.start_position().row + 1,
        is_type_only: false,
        is_runtime_value: true,
        is_dynamic: true,
    });
}

/// Static directory prefix of an interpolated template-literal import path.
///
/// `static_prefix` is the literal text that precedes the first `${…}`
/// substitution (`../a/b/${x}` → `../a/b/`, `./locales/${lang}.ts` →
/// `./locales/`). Returns the directory of that prefix: `../a/b/` → `../a/b`,
/// `./locales/` → `./locales`. Returns `None` when the prefix is not relative
/// (a bare-package or alias specifier, whose target directory is not in the
/// input set) or when no directory separator precedes the substitution
/// (`./${name}` — the whole importer directory, too broad to mark referenced).
fn template_static_dir(static_prefix: &str) -> Option<String> {
    if !static_prefix.starts_with('.') {
        return None;
    }
    let dir = static_prefix.rsplit_once('/')?.0;
    if dir.is_empty() {
        return None;
    }
    Some(dir.to_string())
}

/// Capture `require('./foo')` as a namespace-style import edge.
fn extract_require(node: Node, source: &[u8], out: &mut Vec<ImportedSymbol>) {
    let Some(callee) = node.child_by_field_name("function") else {
        return;
    };
    if callee.kind() != "identifier" || text_of(callee, source) != "require" {
        return;
    }
    let Some(args) = node.child_by_field_name("arguments") else {
        return;
    };
    let mut cursor = args.walk();
    let Some(first_arg) = args.named_children(&mut cursor).next() else {
        return;
    };
    if first_arg.kind() != "string" {
        return;
    }
    let raw = text_of(first_arg, source);
    let specifier = raw.trim_matches(|c| c == '\'' || c == '"' || c == '`');
    if specifier.is_empty() {
        return;
    }
    out.push(ImportedSymbol {
        local_name: String::new(),
        imported_name: "*".into(),
        kind: ImportKind::Namespace,
        specifier: specifier.to_string(),
        source_path: None,
        line: node.start_position().row + 1,
        is_type_only: false,
        is_runtime_value: true,
        is_dynamic: false,
    });
}

/// Capture `import.meta.glob(pattern)` / `import.meta.globEager(pattern)` glob
/// patterns from a tree-sitter TS/JS `call_expression` (Vue SFC scripts and the
/// differential-parity path). Vite's build-time glob import pulls in every
/// project module matching `pattern`, so the string-literal pattern(s) are
/// collected here and resolved to namespace-import edges in `ImportIndex::build`.
/// A leading type argument (`import.meta.glob<T>('./x/*.ts')`) sits in the
/// call's `type_arguments`, not `arguments`, so the value string is reached
/// directly. Both the single-string and array-of-strings argument forms are
/// handled, and the array form's patterns share the call's eagerness. Mirrors
/// [`oxc_extract_glob_import`].
fn extract_glob_import(node: Node, source: &[u8], out: &mut Vec<GlobImport>) {
    let Some(callee) = node.child_by_field_name("function") else {
        return;
    };
    // Match the whole `import.meta.glob` member chain by text — robust to how the
    // grammar nests `import.meta` — never an arbitrary `something.glob(...)`. Type
    // arguments (`import.meta.glob<T>(...)`) are a separate call field, so the
    // callee text stays exactly the member chain.
    let callee_text = text_of(callee, source);
    if callee_text != "import.meta.glob" && callee_text != "import.meta.globEager" {
        return;
    }
    let Some(args) = node.child_by_field_name("arguments") else {
        return;
    };
    // Vite's signature is `glob(pattern, options)`: the first value argument is
    // the pattern, the second the options object. An interleaved comment is a
    // named child of the argument list, so it is filtered out to keep these
    // positions aligned with the oxc path's `call.arguments`.
    let mut cursor = args.walk();
    let mut value_args = args
        .named_children(&mut cursor)
        .filter(|arg| arg.kind() != "comment");
    let Some(pattern_arg) = value_args.next() else {
        return;
    };
    // `globEager` is eager by definition; `glob` only when its options say so.
    let is_eager = callee_text == "import.meta.globEager"
        || value_args
            .next()
            .is_some_and(|options| glob_options_are_eager(options, source));
    let line = node.start_position().row + 1;
    match pattern_arg.kind() {
        "string" => {
            push_glob_pattern(
                &glob_string_literal(pattern_arg, source),
                line,
                is_eager,
                out,
            );
        }
        "array" => {
            let mut inner = pattern_arg.walk();
            for el in pattern_arg.named_children(&mut inner) {
                if el.kind() == "string" {
                    push_glob_pattern(&glob_string_literal(el, source), line, is_eager, out);
                }
            }
        }
        _ => {}
    }
}

/// `true` when a tree-sitter `import.meta.glob` options argument sets
/// `eager: true`. Every other shape — a non-object argument, a missing or
/// non-`true` `eager`, a computed or shorthand key, a value the AST cannot
/// resolve to the literal `true` — leaves the glob lazy, which is both Vite's
/// default and the conservative direction for the deferred-edge consumers.
/// Mirrors [`oxc_glob_options_are_eager`].
fn glob_options_are_eager(options: Node, source: &[u8]) -> bool {
    if options.kind() != "object" {
        return false;
    }
    let mut cursor = options.walk();
    options.named_children(&mut cursor).any(|prop| {
        // Only a `key: value` pair can carry a literal `true`; a shorthand
        // (`{ eager }`) and a spread (`{ ...opts }`) are distinct node kinds. A
        // computed key (`{ ['eager']: true }`) does form a pair — the key match
        // below is what rejects it.
        if prop.kind() != "pair" {
            return false;
        }
        let (Some(key), Some(value)) = (
            prop.child_by_field_name("key"),
            prop.child_by_field_name("value"),
        ) else {
            return false;
        };
        let key_name = match key.kind() {
            "property_identifier" => text_of(key, source),
            "string" => glob_string_literal(key, source),
            _ => return false,
        };
        key_name == "eager" && value.kind() == "true"
    })
}

/// The unquoted text of a tree-sitter `string` node.
fn glob_string_literal(node: Node, source: &[u8]) -> String {
    text_of(node, source)
        .trim_matches(|c| c == '\'' || c == '"' || c == '`')
        .to_string()
}

/// Record a non-empty glob pattern with the 1-based line of its call site and
/// the eagerness of the call it came from.
fn push_glob_pattern(pattern: &str, line: usize, is_eager: bool, out: &mut Vec<GlobImport>) {
    if !pattern.is_empty() {
        out.push(GlobImport {
            pattern: pattern.to_string(),
            line,
            is_eager,
        });
    }
}

/// Extract (imported_name, local_name) from an `import_specifier`. Handles
/// both `{ a }` (both names equal) and `{ a as b }` (imported=a, local=b).
fn import_specifier_names(spec: Node, source: &[u8]) -> (String, String) {
    // tree-sitter-typescript names the children `name` and `alias` via fields,
    // but we can't rely on field_name availability across grammar versions —
    // fall back to positional: first identifier = imported, second = local.
    let ids: Vec<Node> = spec
        .named_children(&mut spec.walk())
        .filter(|c| c.kind() == "identifier")
        .collect();
    match ids.as_slice() {
        [single] => {
            let n = text_of(*single, source);
            (n.clone(), n)
        }
        [imported, local, ..] => (text_of(*imported, source), text_of(*local, source)),
        [] => (String::new(), String::new()),
    }
}

fn extract_export(node: Node, source: &[u8], out: &mut Vec<ExportedSymbol>) {
    // Exports nested inside a `namespace Foo { … }` / `module Foo { … }` body are
    // scoped to that namespace — reachable only as `Foo.X`, never as a
    // module-level binding. The namespace itself is recorded as the module-level
    // export by its enclosing `export_statement`; its members are skipped, so two
    // namespaces may each export an `X` without it being a module-level duplicate.
    if is_in_ts_namespace_body(node) {
        return;
    }

    let line = node.start_position().row + 1;

    // `export * from './m'` is a bare `*` token child of export_statement.
    // `export * as ns from './m'` nests the `*` inside a `namespace_export`
    // node, so the wildcard is detected via either shape.
    let has_star = node
        .children(&mut node.walk())
        .any(|c| c.kind() == "*" || c.kind() == "namespace_export");
    let source_str = find_specifier_string(node, source);

    if let Some(src) = &source_str
        && has_star
    {
        // Distinguish `export * as ns from '…'` (named re-export under `ns`)
        // from bare `export * from '…'`.
        if let Some(ns) = node
            .named_children(&mut node.walk())
            .find(|c| c.kind() == "namespace_export")
            && let Some(id) = ns
                .named_children(&mut ns.walk())
                .find(|c| c.kind() == "identifier")
        {
            out.push(ExportedSymbol {
                name: text_of(id, source),
                kind: ExportKind::ReExport,
                line,
                reexport_source: Some(src.clone()),
                params: Vec::new(),
                is_type_only: false,
                local_name: None,
                is_primitive_literal: false,
                is_vue_ref_factory: false,
                is_pinia_store_factory: false,
                is_vue_reactive_object: false,
                bound_positional_params: None,
                callable_member_bounds: Vec::new(),
                is_string_literal_const: false,
            });
            return;
        }
        out.push(ExportedSymbol {
            name: "*".into(),
            kind: ExportKind::StarReExport,
            line,
            reexport_source: Some(src.clone()),
            params: Vec::new(),
            is_type_only: false,
            local_name: None,
            is_primitive_literal: false,
            is_vue_ref_factory: false,
            is_pinia_store_factory: false,
            is_vue_reactive_object: false,
            bound_positional_params: None,
            callable_member_bounds: Vec::new(),
            is_string_literal_const: false,
        });
        return;
    }

    // `export { a, b as c } [from '…']`
    if let Some(clause) = node
        .named_children(&mut node.walk())
        .find(|c| c.kind() == "export_clause")
    {
        let kind = if source_str.is_some() {
            ExportKind::ReExport
        } else {
            ExportKind::Named
        };
        let mut cursor = clause.walk();
        for spec in clause.named_children(&mut cursor) {
            if spec.kind() != "export_specifier" {
                continue;
            }
            // Same positional logic as import_specifier: first ident = local
            // export source, second (if present) = exported name. For
            // re-exports, the exported name is what outside callers see.
            let ids: Vec<Node> = spec
                .named_children(&mut spec.walk())
                .filter(|c| c.kind() == "identifier")
                .collect();
            let (name, local_name) = match ids.as_slice() {
                [single] => (text_of(*single, source), None),
                [local, aliased, ..] => (text_of(*aliased, source), Some(text_of(*local, source))),
                [] => continue,
            };
            out.push(ExportedSymbol {
                name,
                kind,
                line,
                reexport_source: source_str.clone(),
                params: Vec::new(),
                is_type_only: false,
                local_name,
                is_primitive_literal: false,
                is_vue_ref_factory: false,
                is_pinia_store_factory: false,
                is_vue_reactive_object: false,
                bound_positional_params: None,
                callable_member_bounds: Vec::new(),
                is_string_literal_const: false,
            });
        }
        return;
    }

    // `export default …`
    let is_default = node
        .children(&mut node.walk())
        .any(|c| c.kind() == "default");
    if is_default {
        out.push(ExportedSymbol {
            name: "default".into(),
            kind: ExportKind::Default,
            line,
            reexport_source: None,
            params: Vec::new(),
            is_type_only: false,
            local_name: default_export_local_name(node, source),
            is_primitive_literal: false,
            is_vue_ref_factory: false,
            is_pinia_store_factory: false,
            is_vue_reactive_object: false,
            bound_positional_params: default_export_bound_positional_params(node, source),
            callable_member_bounds: Vec::new(),
            is_string_literal_const: false,
        });
        return;
    }

    // `export function foo` / `export class Foo` / `export const foo = …` /
    // `export type Foo = …` / `export interface Foo` / `export enum Foo`.
    // Ambient `export declare …` wraps its declaration in an
    // `ambient_declaration` node; recurse into it so the body-less ambient
    // forms (`export declare function/const/class/namespace/enum`) are indexed
    // as real named exports.
    for child in node.named_children(&mut node.walk()) {
        if child.kind() == "ambient_declaration" {
            // The inner declaration of `export declare …` is a real named
            // export. Its body-less `function_signature` is an ambient
            // function (not an overload), so it must be indexed here — unlike a
            // bare `function_signature` directly under `export_statement`,
            // which is an overload signature and is skipped below.
            if let Some(inner) = child
                .named_children(&mut child.walk())
                .find(|c| c.kind() != "comment")
            {
                if inner.kind() == "function_signature" {
                    if let Some(id) = inner
                        .named_children(&mut inner.walk())
                        .find(|c| c.kind() == "identifier")
                    {
                        out.push(ExportedSymbol {
                            name: text_of(id, source),
                            kind: ExportKind::Named,
                            line,
                            reexport_source: None,
                            params: extract_params(inner, source),
                            is_type_only: false,
                            local_name: None,
                            is_primitive_literal: false,
                            is_vue_ref_factory: false,
                            is_pinia_store_factory: false,
                            is_vue_reactive_object: false,
                            bound_positional_params: fn_bound_positional_params(inner),
                            callable_member_bounds: Vec::new(),
                            is_string_literal_const: false,
                        });
                    }
                } else {
                    extract_declaration_export(inner, source, line, out);
                }
            }
            continue;
        }
        extract_declaration_export(child, source, line, out);
    }
}

/// True when `node` sits inside a TypeScript namespace/module body — some
/// ancestor is an `internal_module` (`namespace Foo`) or `module` (`module Foo`)
/// node. tree-sitter analogue of `oxc_helpers::is_in_ts_namespace`.
fn is_in_ts_namespace_body(node: Node) -> bool {
    let mut current = node.parent();
    while let Some(parent) = current {
        if matches!(parent.kind(), "internal_module" | "module") {
            return true;
        }
        current = parent.parent();
    }
    false
}

/// Extract exported name(s) from a declaration node directly under an
/// `export_statement`. A bare `function_signature` (overload signature) is
/// deliberately not matched, so an overloaded `export function` yields one
/// export, not two; ambient `export declare function` is handled separately by
/// the caller.
fn extract_declaration_export(
    child: Node,
    source: &[u8],
    line: usize,
    out: &mut Vec<ExportedSymbol>,
) {
    match child.kind() {
        "function_declaration" | "generator_function_declaration" => {
            if let Some(id) = child
                .named_children(&mut child.walk())
                .find(|c| c.kind() == "identifier")
            {
                let params = extract_params(child, source);
                out.push(ExportedSymbol {
                    name: text_of(id, source),
                    kind: ExportKind::Named,
                    line,
                    reexport_source: None,
                    params,
                    is_type_only: false,
                    local_name: None,
                    is_primitive_literal: false,
                    is_vue_ref_factory: false,
                    is_pinia_store_factory: false,
                    is_vue_reactive_object: false,
                    bound_positional_params: fn_bound_positional_params(child),
                    callable_member_bounds: Vec::new(),
                    is_string_literal_const: false,
                });
            }
        }
        "class_declaration" | "abstract_class_declaration" => {
            if let Some(id) = child
                .named_children(&mut child.walk())
                .find(|c| c.kind() == "identifier" || c.kind() == "type_identifier")
            {
                out.push(ExportedSymbol {
                    name: text_of(id, source),
                    kind: ExportKind::Named,
                    line,
                    reexport_source: None,
                    params: Vec::new(),
                    is_type_only: false,
                    local_name: None,
                    is_primitive_literal: false,
                    is_vue_ref_factory: false,
                    is_pinia_store_factory: false,
                    is_vue_reactive_object: false,
                    bound_positional_params: None,
                    callable_member_bounds: Vec::new(),
                    is_string_literal_const: false,
                });
            }
        }
        "lexical_declaration" | "variable_declaration" => {
            // `const a = 1, b = 2` can export multiple names, and the
            // LHS may also be a destructuring pattern:
            // `export const { signIn, signOut } = authClient` —
            // every property identifier in the pattern is a real
            // export. Same for array patterns and nested ones.
            let mut inner = child.walk();
            for decl in child.named_children(&mut inner) {
                if decl.kind() != "variable_declarator" {
                    continue;
                }
                let Some(name_node) = decl
                    .named_children(&mut decl.walk())
                    .find(|c| is_binding_pattern_kind(c.kind()))
                else {
                    continue;
                };
                // Only a single plain-identifier binding has one value to
                // attribute; a destructuring pattern (`{ a } = obj`) binds
                // several names from one initializer, none of them a standalone
                // literal.
                let is_primitive_literal = name_node.kind() == "identifier"
                    && declarator_binds_primitive_literal(decl, source);
                let is_vue_ref_factory = name_node.kind() == "identifier"
                    && declarator_binds_call_to(
                        decl,
                        source,
                        crate::oxc_helpers::VUE_REF_FACTORIES,
                    );
                let is_pinia_store_factory = name_node.kind() == "identifier"
                    && declarator_binds_call_to(
                        decl,
                        source,
                        &[crate::oxc_helpers::PINIA_STORE_FACTORY],
                    );
                let is_vue_reactive_object = name_node.kind() == "identifier"
                    && declarator_binds_call_to(
                        decl,
                        source,
                        crate::oxc_helpers::VUE_DEEP_REACTIVE_FACTORIES,
                    );
                let bound_positional_params = declarator_bound_positional_params(decl);
                // Parity with the same-file const-string predicate in
                // security_detect_non_literal_regexp: a single-identifier `const`
                // bound to a string literal or a substitution-free template literal.
                let is_string_literal_const = name_node.kind() == "identifier"
                    && node_is_const_declaration(child)
                    && declarator_binds_string_literal(decl);
                let mut names = Vec::new();
                collect_pattern_names(name_node, source, &mut names);
                for name in names {
                    out.push(ExportedSymbol {
                        name,
                        kind: ExportKind::Named,
                        line,
                        reexport_source: None,
                        params: Vec::new(),
                        is_type_only: false,
                        local_name: None,
                        is_primitive_literal,
                        is_vue_ref_factory,
                        is_pinia_store_factory,
                        is_vue_reactive_object,
                        bound_positional_params,
                        // Member bounds need the module's type declarations,
                        // which only the oxc extractor resolves (see
                        // `ExportedSymbol::callable_member_bounds`).
                        callable_member_bounds: Vec::new(),
                        is_string_literal_const,
                    });
                }
            }
        }
        "type_alias_declaration" | "interface_declaration" => {
            if let Some(id) = child
                .named_children(&mut child.walk())
                .find(|c| c.kind() == "type_identifier" || c.kind() == "identifier")
            {
                out.push(ExportedSymbol {
                    name: text_of(id, source),
                    kind: ExportKind::Named,
                    line,
                    reexport_source: None,
                    params: Vec::new(),
                    is_type_only: true,
                    local_name: None,
                    is_primitive_literal: false,
                    is_vue_ref_factory: false,
                    is_pinia_store_factory: false,
                    is_vue_reactive_object: false,
                    bound_positional_params: None,
                    callable_member_bounds: Vec::new(),
                    is_string_literal_const: false,
                });
            }
        }
        "enum_declaration" => {
            if let Some(id) = child
                .named_children(&mut child.walk())
                .find(|c| c.kind() == "type_identifier" || c.kind() == "identifier")
            {
                out.push(ExportedSymbol {
                    name: text_of(id, source),
                    kind: ExportKind::Named,
                    line,
                    reexport_source: None,
                    params: Vec::new(),
                    is_type_only: false,
                    local_name: None,
                    is_primitive_literal: false,
                    is_vue_ref_factory: false,
                    is_pinia_store_factory: false,
                    is_vue_reactive_object: false,
                    bound_positional_params: None,
                    callable_member_bounds: Vec::new(),
                    is_string_literal_const: false,
                });
            }
        }
        "internal_module" | "module" => {
            // `export [declare] namespace Foo { … }` / `module Foo { … }`.
            if let Some(id) = child
                .named_children(&mut child.walk())
                .find(|c| c.kind() == "identifier")
            {
                out.push(ExportedSymbol {
                    name: text_of(id, source),
                    kind: ExportKind::Named,
                    line,
                    reexport_source: None,
                    params: Vec::new(),
                    is_type_only: false,
                    local_name: None,
                    is_primitive_literal: false,
                    is_vue_ref_factory: false,
                    is_pinia_store_factory: false,
                    is_vue_reactive_object: false,
                    bound_positional_params: None,
                    callable_member_bounds: Vec::new(),
                    is_string_literal_const: false,
                });
            }
        }
        _ => {}
    }
}

/// Find the `string` child of an import/export statement — the module
/// specifier. Returns the unquoted contents.
fn find_specifier_string(node: Node, source: &[u8]) -> Option<String> {
    let str_node = node
        .named_children(&mut node.walk())
        .find(|c| c.kind() == "string")?;
    let raw = text_of(str_node, source);
    Some(
        raw.trim_matches(|c| c == '\'' || c == '"' || c == '`')
            .to_string(),
    )
}

fn text_of(node: Node, source: &[u8]) -> String {
    node.utf8_text(source).unwrap_or("").to_string()
}

/// Tree-sitter node kinds that can sit on the LHS of a
/// `variable_declarator`: a single name, or an object / array pattern.
fn is_binding_pattern_kind(kind: &str) -> bool {
    matches!(
        kind,
        "identifier" | "object_pattern" | "array_pattern" | "rest_pattern"
    )
}

/// True when a `variable_declarator` initializes its binding directly with a
/// string, number, or boolean literal (`= "lit"`, `= 12345`, `= true`). The
/// tree-sitter analogue of `oxc_helpers::is_primitive_literal`: a `value` that
/// is a call, member access, template string, or any compound expression is not
/// a primitive literal and returns `false`, keeping a stored secret
/// distinguishable from an inline constant.
fn declarator_binds_primitive_literal(decl: Node, source: &[u8]) -> bool {
    let Some(value) = decl.child_by_field_name("value") else {
        return false;
    };
    match value.kind() {
        "string" | "true" | "false" => true,
        // tree-sitter-typescript has no `bigint` node: `123n` is a `number`
        // whose text carries the `n` suffix. Exclude it so a BigInt literal is
        // treated as non-literal, matching both the oxc extractor (distinct
        // `BigIntLiteral`) and the same-file `oxc_helpers::is_primitive_literal`.
        "number" => value.utf8_text(source).is_ok_and(|t| !t.ends_with('n')),
        _ => false,
    }
}

/// True when `decl` is a `const` declaration. `let`/`const` both parse to
/// `lexical_declaration` (distinguished by the `kind` field); `var` parses to
/// `variable_declaration` and is never `const`.
fn node_is_const_declaration(decl: Node) -> bool {
    decl.kind() == "lexical_declaration"
        && decl
            .child_by_field_name("kind")
            .is_some_and(|k| k.kind() == "const")
}

/// True when a `variable_declarator` initializes its binding directly with a
/// string literal or a substitution-free template literal (`= "lit"`, `` = `lit` ``).
/// A template carrying a `${}` substitution is not a compile-time-fixed string
/// and returns `false`. The tree-sitter analogue of the same-file const-string
/// predicate in `security_detect_non_literal_regexp`.
fn declarator_binds_string_literal(decl: Node) -> bool {
    let Some(value) = decl.child_by_field_name("value") else {
        return false;
    };
    match value.kind() {
        "string" => true,
        "template_string" => !value
            .children(&mut value.walk())
            .any(|c| c.kind() == "template_substitution"),
        _ => false,
    }
}

/// True when the declarator's initializer is a direct call to one of `factories`
/// — `export const x = ref(0)`, `export const useX = defineStore(id, …)`,
/// `export const store = reactive({…})`. The callee must be a plain identifier,
/// so a member call (`vue.ref(…)`) or a non-factory call does not match.
///
/// The name alone is the evidence recorded here: whether it really is Vue's or
/// Pinia's is verified on the consumer side, which owns the importing module's
/// symbol table (`oxc_helpers::is_vue_ref_binding`,
/// `oxc_helpers::is_pinia_store_binding`).
fn declarator_binds_call_to(decl: Node, source: &[u8], factories: &[&str]) -> bool {
    let Some(value) = decl.child_by_field_name("value") else {
        return false;
    };
    if value.kind() != "call_expression" {
        return false;
    }
    let Some(callee) = value.child_by_field_name("function") else {
        return false;
    };
    callee.kind() == "identifier"
        && callee
            .utf8_text(source)
            .is_ok_and(|name| factories.contains(&name))
}

/// Walk a destructuring binding pattern and push every introduced
/// identifier name into `out`. Handles object, array, nested, default,
/// and rest patterns:
///
/// - `{ a, b }`                → `a`, `b`
/// - `{ a: renamedA }`         → `renamedA`
/// - `{ a = 1 }`               → `a`
/// - `[a, b, ...rest]`         → `a`, `b`, `rest`
/// - `{ a: { b }, ...rest }`   → `b`, `rest`
pub(crate) fn collect_pattern_names(node: Node, source: &[u8], out: &mut Vec<String>) {
    match node.kind() {
        "identifier" => out.push(text_of(node, source)),
        "shorthand_property_identifier_pattern" => out.push(text_of(node, source)),
        "object_pattern" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                collect_pattern_names(child, source, out);
            }
        }
        "array_pattern" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                collect_pattern_names(child, source, out);
            }
        }
        "pair_pattern" => {
            // `{ a: localName }` — the value side is what's actually bound.
            if let Some(value) = node.child_by_field_name("value") {
                collect_pattern_names(value, source, out);
            }
        }
        "assignment_pattern" | "object_assignment_pattern" => {
            // `{ a = 1 }` / `[a = 1]` — the left side is the binding.
            if let Some(left) = node.child_by_field_name("left") {
                collect_pattern_names(left, source, out);
            }
        }
        "rest_pattern" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                collect_pattern_names(child, source, out);
            }
        }
        _ => {}
    }
}

/// True when a formal-parameter-list child is a rest parameter — a bare
/// `rest_pattern` in the JavaScript grammar, or a `required_parameter` wrapping
/// one in the TypeScript grammar.
fn is_rest_parameter(param: Node) -> bool {
    param.kind() == "rest_pattern"
        || param
            .child_by_field_name("pattern")
            .is_some_and(|pattern| pattern.kind() == "rest_pattern")
}

/// How many leading arguments a callable binds to *positional* parameters — the
/// tree-sitter analogue of `oxc_helpers::bound_positional_params`. `Some(0)`
/// when it declares none, including a lone rest (`(...args)`), a sink that never
/// names a positional parameter (#825); `Some(n)` for `n` positional parameters
/// and no rest. `None` when a rest *follows* positional parameters
/// (`(x, ...rest)`, where `rest` absorbs every further argument) and for a
/// parameter list longer than `u8::MAX`.
fn fn_bound_positional_params(fn_node: Node) -> Option<u8> {
    // A single unparenthesized arrow parameter (`x => …`) is exactly one param.
    if fn_node.child_by_field_name("parameter").is_some() {
        return Some(1);
    }
    let Some(params) = fn_node.child_by_field_name("parameters") else {
        return Some(0); // no parameter list → zero parameters
    };
    // Every named child of the parameter list is a formal parameter except an
    // interleaved comment.
    let mut positional = 0u8;
    let mut has_rest = false;
    let mut cursor = params.walk();
    for child in params.named_children(&mut cursor) {
        match child.kind() {
            "comment" => {}
            _ if is_rest_parameter(child) => has_rest = true,
            _ => positional = positional.checked_add(1)?,
        }
    }
    (!has_rest || positional == 0).then_some(positional)
}

/// The positional-parameter bound of a `variable_declarator`'s initializer when
/// it is an arrow or function expression (see [`fn_bound_positional_params`]).
/// `None` for any other initializer — or none — which is not a
/// statically-visible callable.
fn declarator_bound_positional_params(decl: Node) -> Option<u8> {
    let value = decl.child_by_field_name("value")?;
    matches!(value.kind(), "arrow_function" | "function_expression")
        .then(|| fn_bound_positional_params(value))?
}

/// The local binding name of a bare-identifier default export — the `X` in
/// `export default X`, where `X` is a plain identifier naming an existing module
/// binding (`export const i18n = …; export default i18n;` → `Some("i18n")`). The
/// bare-identifier spelling of `export { X as default }`: both make the default
/// export the same value as the named binding `X`, so a consumer's
/// `import X from '…'` is equivalent to `import { X }`. `None` for every other
/// default value — a function/class declaration, a literal, an object, a call, a
/// member expression — which introduces a fresh default distinct from any named
/// binding. The tree-sitter analogue of [`oxc_default_export_local_name`].
fn default_export_local_name(export_node: Node, source: &[u8]) -> Option<String> {
    let mut cursor = export_node.walk();
    export_node
        .named_children(&mut cursor)
        .find(|child| child.kind() == "identifier")
        .map(|ident| text_of(ident, source))
}

/// The positional-parameter bound of an `export default …` statement's exported
/// value — the default-export analogue of the named-export arity signals
/// ([`fn_bound_positional_params`] / [`declarator_bound_positional_params`]).
/// Handles a directly-exported arrow/function (`export default (x) => …`,
/// `export default function (x) {}`) and a bare identifier
/// (`export default notEmpty`) resolved to its module-local `const`/`function`
/// binding. Any other exported value — a class, a literal, a member
/// expression — is not a statically-visible callable and yields `None`.
fn default_export_bound_positional_params(export_node: Node, source: &[u8]) -> Option<u8> {
    let mut cursor = export_node.walk();
    for child in export_node.named_children(&mut cursor) {
        match child.kind() {
            "function_declaration"
            | "generator_function_declaration"
            | "arrow_function"
            | "function_expression" => return fn_bound_positional_params(child),
            "identifier" => {
                return default_export_identifier_bound_positional_params(
                    export_node,
                    child,
                    source,
                );
            }
            _ => {}
        }
    }
    None
}

/// Resolve `export default <ident>` to a module-local binding of `ident` and
/// report its positional-parameter bound. Scans the enclosing module's top-level
/// declarations (both bare and `export`-prefixed) for a matching
/// `const`/`function` and reuses the named-export arity helpers. A name that is
/// absent, imported, or not a statically-visible callable yields `None`.
fn default_export_identifier_bound_positional_params(
    export_node: Node,
    ident: Node,
    source: &[u8],
) -> Option<u8> {
    let name = text_of(ident, source);
    let mut root = export_node;
    while let Some(parent) = root.parent() {
        root = parent;
    }
    let mut cursor = root.walk();
    for stmt in root.named_children(&mut cursor) {
        // `export const notEmpty = …` / `export function notEmpty(…) {}` nest the
        // declaration one level under an `export_statement`; a bare
        // `const notEmpty = …` is the top-level node itself.
        let decl = if stmt.kind() == "export_statement" {
            let mut sub = stmt.walk();
            stmt.named_children(&mut sub).find(|c| {
                matches!(
                    c.kind(),
                    "lexical_declaration"
                        | "variable_declaration"
                        | "function_declaration"
                        | "generator_function_declaration"
                )
            })
        } else {
            Some(stmt)
        };
        let Some(decl) = decl else {
            continue;
        };
        if let Some(binding) = named_declaration_binding(decl, &name, source) {
            return match binding.kind() {
                "variable_declarator" => declarator_bound_positional_params(binding),
                _ => fn_bound_positional_params(binding),
            };
        }
    }
    None
}

/// The node binding `name` in `decl` — the `function_declaration` itself, or the
/// `variable_declarator` of a `const`/`let`/`var` list — or `None` when `decl`
/// does not declare `name`.
fn named_declaration_binding<'t>(decl: Node<'t>, name: &str, source: &[u8]) -> Option<Node<'t>> {
    match decl.kind() {
        "function_declaration" | "generator_function_declaration" => {
            let id = decl.child_by_field_name("name")?;
            (text_of(id, source) == name).then_some(decl)
        }
        "lexical_declaration" | "variable_declaration" => {
            let mut cursor = decl.walk();
            decl.named_children(&mut cursor).find(|d| {
                d.kind() == "variable_declarator"
                    && d.child_by_field_name("name")
                        .is_some_and(|nm| nm.kind() == "identifier" && text_of(nm, source) == name)
            })
        }
        _ => None,
    }
}

/// Extract parameter names from a function declaration node.
fn extract_params(node: Node, source: &[u8]) -> Vec<String> {
    let Some(params) = node.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let mut result = Vec::new();
    let mut cursor = params.walk();
    for child in params.named_children(&mut cursor) {
        match child.kind() {
            "identifier" => {
                result.push(text_of(child, source));
            }
            "required_parameter" | "optional_parameter" => {
                if let Some(id) = child.child_by_field_name("pattern")
                    && id.kind() == "identifier"
                {
                    result.push(text_of(id, source));
                }
            }
            _ => {}
        }
    }
    result
}

// ===========================================================================
// oxc-based extraction (TS/JS/TSX) — byte-exact equivalent of the tree-sitter
// path above. Replicates `extract_for`'s TS dispatch and every helper it calls
// (`extract_import` / `extract_export` / `extract_call` / `extract_dynamic_import`
// / `extract_require`) using the typed oxc AST. The Rust and Vue paths stay on
// tree-sitter. Not yet wired into `build()`; validated by the differential test
// `oxc_matches_treesitter` below.
// ===========================================================================

/// 1-based line of `offset` = 1 + count of `\n` bytes in `source[..offset]`.
/// Matches tree-sitter's `start_position().row + 1`.
/// Byte offsets of every line start (index 0 + the byte after each `\n`).
/// Built once per file so line/column lookups are O(log lines) binary searches
/// instead of an O(offset) rescan per import/export/call node.
fn oxc_line_starts(source: &str) -> Vec<usize> {
    let mut starts = Vec::with_capacity(source.len() / 32 + 1);
    starts.push(0);
    starts.extend(
        source
            .bytes()
            .enumerate()
            .filter(|(_, b)| *b == b'\n')
            .map(|(i, _)| i + 1),
    );
    starts
}

/// 1-based line number of `offset`, matching tree-sitter's
/// `start_position().row + 1`.
fn oxc_line_at(lines: &[usize], offset: usize) -> usize {
    lines.partition_point(|&start| start <= offset)
}

/// 1-based column of `offset` as a BYTE offset from the last `\n` before it,
/// matching tree-sitter's `start_position().column + 1` (tree-sitter columns
/// are byte offsets, not char counts).
fn oxc_column_at(lines: &[usize], offset: usize) -> usize {
    let line = lines.partition_point(|&start| start <= offset);
    (offset - lines[line - 1]) + 1
}

/// oxc equivalent of `extract_for`'s TS/JS/TSX branch. Returns the same
/// `FileExtract` (same elements, same order) as the tree-sitter path.
/// `source` is the file text; `path` selects the oxc `SourceType`.
fn extract_ts_oxc(source: &str, path: &Path) -> Option<FileExtract> {
    use oxc_allocator::Allocator;
    use oxc_ast::AstKind;
    use oxc_parser::Parser as OxcParser;

    let source_type = crate::oxc_helpers::source_type_for_path(path);
    let allocator = Allocator::default();
    let parse_ret = OxcParser::new(&allocator, source, source_type).parse();
    let semantic = oxc_semantic::SemanticBuilder::new()
        .build(&parse_ret.program)
        .semantic;

    let mut exports = Vec::new();
    let mut imports = Vec::new();
    let mut calls = Vec::new();
    let mut dynamic_dirs = Vec::new();
    let mut glob_imports = Vec::new();
    let mut module_augmentations: Vec<ModuleAugmentation> = Vec::new();
    let mut dom_tree_methods = DomTreeMethods::default();
    let lines = oxc_line_starts(source);

    // Pre-order over `nodes().iter()` (NodeId order == SemanticBuilder visit
    // order == pre-order DFS), the same traversal `walk_tree` performs.
    for node in semantic.nodes().iter() {
        match node.kind() {
            AstKind::ImportDeclaration(import) => {
                oxc_extract_import(&lines, import, &semantic, &mut imports);
            }
            // `import X = require("pkg")` (TypeScript CommonJS interop): a real
            // import of `pkg`, semantically equivalent to `import X from "pkg"`
            // for CJS modules. Only the external `require(...)` form names a
            // module; `import X = Foo.Bar` aliases an in-scope namespace and is
            // not an import edge.
            AstKind::TSImportEqualsDeclaration(import_eq) => {
                oxc_extract_import_equals(&lines, import_eq, &mut imports);
            }
            // Exports nested inside a `declare module '...'` / `declare global`
            // block are TypeScript module augmentations: the compiler merges them
            // into another module's types, so they are never imported by name and
            // must not be counted as project exports (else dead-export flags them).
            //
            // Exports nested inside a `namespace Foo { … }` / `module Foo { … }`
            // body are scoped to that namespace: `export interface X` there is
            // reachable only as `Foo.X`, never as a module-level binding. The
            // namespace itself (`export namespace Foo`) is recorded as the
            // module-level export; its members are not, so two namespaces may each
            // export an `X` without it being a module-level duplicate.
            AstKind::ExportNamedDeclaration(export)
                if !crate::oxc_helpers::is_in_ambient_declaration(node.id(), &semantic)
                    && !crate::oxc_helpers::is_in_ts_namespace(node.id(), &semantic) =>
            {
                oxc_extract_export_named(&lines, export, &semantic, &mut exports);
            }
            AstKind::ExportAllDeclaration(export)
                if !crate::oxc_helpers::is_in_ambient_declaration(node.id(), &semantic)
                    && !crate::oxc_helpers::is_in_ts_namespace(node.id(), &semantic) =>
            {
                oxc_extract_export_all(&lines, export, &mut exports);
            }
            AstKind::ExportDefaultDeclaration(export)
                if !crate::oxc_helpers::is_in_ambient_declaration(node.id(), &semantic)
                    && !crate::oxc_helpers::is_in_ts_namespace(node.id(), &semantic) =>
            {
                exports.push(ExportedSymbol {
                    name: "default".into(),
                    kind: ExportKind::Default,
                    line: oxc_line_at(&lines, export.span.start as usize),
                    reexport_source: None,
                    params: Vec::new(),
                    is_type_only: false,
                    local_name: oxc_default_export_local_name(&export.declaration),
                    is_primitive_literal: false,
                    is_vue_ref_factory: false,
                    is_pinia_store_factory: false,
                    is_vue_reactive_object: false,
                    bound_positional_params: oxc_default_export_bound_positional_params(
                        &export.declaration,
                        &semantic,
                    ),
                    callable_member_bounds: Vec::new(),
                    is_string_literal_const: false,
                });
            }
            // `declare module '<specifier>' { … }` — a TypeScript module
            // augmentation. Its block members merge into the augmented module's
            // namespace at compile time, so they are importable from that
            // module even though the target file never declares them. Capture
            // the specifier and member names so `import-named` can fold them
            // into the augmented module's export set (resolved in `build`).
            // A namespace (`namespace Foo { … }`, identifier-named) is not an
            // augmentation and is handled by the export arms above.
            AstKind::TSModuleDeclaration(decl) => {
                if let Some(aug) = oxc_extract_module_augmentation(decl) {
                    module_augmentations.push(aug);
                }
            }
            // CommonJS exports: `module.exports = { … }`, `exports.foo = …`,
            // `module.exports.foo = …`. Node and TS (`esModuleInterop`) treat
            // these property names as named exports, so they are indexed too.
            AstKind::AssignmentExpression(assign) => {
                oxc_extract_cjs_export(&lines, assign, &mut exports);
            }
            AstKind::NewExpression(new_expr) => {
                oxc_extract_call_new(&lines, new_expr, &mut calls);
            }
            AstKind::CallExpression(call) => {
                oxc_extract_require(&lines, call, &mut imports);
                oxc_extract_call_call(&lines, call, &mut calls);
                oxc_extract_glob_import(&lines, call, &mut glob_imports);
            }
            AstKind::ImportExpression(import_expr) => {
                oxc_extract_dynamic_import(&lines, import_expr, &mut imports, &mut dynamic_dirs);
            }
            // A class method named `appendChild` / `removeChild` marks a
            // project-defined tree type (HTML/XML AST, vdom, scene graph, …).
            // See `FileExtract::dom_tree_methods`.
            AstKind::MethodDefinition(method) => {
                use oxc_ast::ast::PropertyKey;
                let name = match &method.key {
                    PropertyKey::StaticIdentifier(id) => Some(id.name.as_str()),
                    PropertyKey::StringLiteral(s) => Some(s.value.as_str()),
                    _ => None,
                };
                if let Some(name) = name {
                    dom_tree_methods.record(name);
                }
            }
            _ => {}
        }
    }

    // JSDoc `@import` tags (TypeScript 5.5+) are type-only imports that live in
    // block-comment text, not in the AST, so the node loop above never sees
    // them. `/** @import { Raw } from 'mdast-util-to-hast' */` is the type-only
    // equivalent of `import type { Raw } from 'mdast-util-to-hast'`: the package
    // is a real dependency. Scan comments for these tags so the specifier flows
    // into the same import set the rest of the index consults.
    for comment in semantic.comments() {
        // Only JSDoc (`/** … */`) block comments — TypeScript honors `@import`
        // there, not in plain `/* … */` blocks. `content_span` strips the `/*`
        // and `*/`, so a JSDoc comment's content starts with the extra `*`.
        if !comment.is_block() {
            continue;
        }
        let body =
            &source[comment.content_span().start as usize..comment.content_span().end as usize];
        if !body.starts_with('*') {
            continue;
        }
        let line = oxc_line_at(&lines, comment.span.start as usize);
        for spec in jsdoc_import_specifiers(body) {
            // A JSDoc `@import` names no module-level binding, so the binding
            // fields stay empty and the kind is `SideEffect` — the same shape as
            // a bare `import '…'`. Only the specifier feeds the bare-specifier
            // collection this entry exists for. Modelling it as `Named` would
            // surface an empty-named entry to rules that iterate named imports
            // (e.g. import-named would look up `""` in the target's exports and
            // report it missing).
            imports.push(ImportedSymbol {
                local_name: String::new(),
                imported_name: String::new(),
                kind: ImportKind::SideEffect,
                specifier: spec,
                source_path: None,
                line,
                is_type_only: true,
                // Erased at compile time — never a runtime-value edge.
                is_runtime_value: false,
                is_dynamic: false,
            });
        }
    }

    Some(FileExtract {
        exports,
        imports,
        calls,
        dynamic_dirs,
        glob_imports,
        mod_decls: Vec::new(),
        declares_opaque_mods: false,
        module_augmentations,
        dom_tree_methods,
        has_use_client: false,
        rust_enums: FxHashMap::default(),
    })
}

/// A `declare module '<specifier>' { … }` augmentation: its target specifier and
/// the member names its block adds to the augmented module's namespace, or `None`
/// when `decl` is not a string-literal-named module (a `namespace`/`module Foo`
/// identifier-named block is not a module augmentation). A member inside an
/// augmentation block is merged into the target module whether or not it carries
/// an `export` keyword, so both bare declarations (`type Foo = …`) and exported
/// ones (`export interface Foo {}`) are collected.
fn oxc_extract_module_augmentation(
    decl: &oxc_ast::ast::TSModuleDeclaration,
) -> Option<ModuleAugmentation> {
    use oxc_ast::ast::{Statement, TSModuleDeclarationBody, TSModuleDeclarationName};

    let TSModuleDeclarationName::StringLiteral(name) = &decl.id else {
        return None;
    };
    let Some(TSModuleDeclarationBody::TSModuleBlock(block)) = &decl.body else {
        return None;
    };

    let mut members = Vec::new();
    for stmt in &block.body {
        // `export type Foo = …` / `export interface Foo {}` / `export const …`.
        if let Statement::ExportNamedDeclaration(export) = stmt {
            if let Some(decl) = &export.declaration {
                oxc_collect_declaration_names(decl, &mut members);
            }
        // Bare `type Foo = …` / `interface Foo {}` — inside an augmentation
        // block these still merge into the target module's namespace.
        } else if let Some(decl) = stmt.as_declaration() {
            oxc_collect_declaration_names(decl, &mut members);
        }
    }

    Some(ModuleAugmentation {
        specifier: name.value.as_str().to_string(),
        members,
    })
}

/// Append the binding name(s) a TypeScript declaration introduces. Covers the
/// declaration kinds that can appear in a module-augmentation block —
/// type aliases, interfaces, enums, functions, classes, and `const`/`let`/`var`
/// bindings (including destructured ones). Nested namespaces/imports inside a
/// block do not contribute importable members of the augmented module, so they
/// are skipped.
fn oxc_collect_declaration_names(decl: &oxc_ast::ast::Declaration, out: &mut Vec<String>) {
    use oxc_ast::ast::Declaration;

    match decl {
        Declaration::TSTypeAliasDeclaration(d) => out.push(d.id.name.as_str().to_string()),
        Declaration::TSInterfaceDeclaration(d) => out.push(d.id.name.as_str().to_string()),
        Declaration::TSEnumDeclaration(d) => out.push(d.id.name.as_str().to_string()),
        Declaration::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.push(id.name.as_str().to_string());
            }
        }
        Declaration::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.push(id.name.as_str().to_string());
            }
        }
        Declaration::VariableDeclaration(var) => {
            for d in &var.declarations {
                oxc_collect_pattern_names(&d.id, out);
            }
        }
        _ => {}
    }
}

/// Module specifiers from every JSDoc `@import … from "<spec>"` tag in a block
/// comment's text. Handles the three forms TypeScript 5.5+ accepts — named
/// (`@import { A, B } from "pkg"`), default (`@import Default from "pkg"`), and
/// namespace (`@import * as NS from "pkg"`) — all of which name the package in
/// the `from` clause, so only the quoted specifier matters. A comment may carry
/// several `@import` tags (one per line), so every match is yielded.
fn jsdoc_import_specifiers(comment_body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = comment_body;
    while let Some(pos) = rest.find("@import") {
        // Advance past this tag before searching the next, so the loop always
        // makes progress even when no `from` clause follows.
        let after_tag = &rest[pos + "@import".len()..];
        rest = after_tag;
        // Bound the search to this tag's text so a tag missing its `from` clause
        // doesn't pull the specifier from the following `@import`.
        let tag_text = match after_tag.find("@import") {
            Some(next) => &after_tag[..next],
            None => after_tag,
        };
        if let Some(spec) = from_clause_specifier(tag_text) {
            out.push(spec.to_string());
        }
    }
    out
}

/// The quoted specifier of the `from` clause in a single JSDoc `@import` tag's
/// text, or `None` when there is none. The real `from` is the `from` keyword
/// whose next non-space token is a quote — a binding or type name that merely
/// *contains* the substring `from` (`{ fromPairs }`, `{ FromSchema }`) is not it,
/// so the scan keeps looking past such matches.
fn from_clause_specifier(tag_text: &str) -> Option<&str> {
    let mut search_from = 0;
    while let Some(rel) = tag_text[search_from..].find("from") {
        let from_end = search_from + rel + "from".len();
        search_from = from_end;
        let after = tag_text[from_end..].trim_start();
        let Some(quote) = after.chars().next() else {
            continue;
        };
        if quote != '\'' && quote != '"' {
            continue;
        }
        let inner = &after[quote.len_utf8()..];
        if let Some(end) = inner.find(quote) {
            let spec = inner[..end].trim();
            if !spec.is_empty() {
                return Some(spec);
            }
        }
    }
    None
}

/// Named export names declared in a TypeScript declaration file (`.d.ts` and
/// variants). Reads and parses the file on demand — declaration files are
/// excluded from the indexed set, so their exports are not in `get_exports`.
///
/// Returns `None` when the declaration cannot be enumerated reliably: the file
/// is unreadable, fails to parse, or contains an `export * from '...'` star
/// re-export (which pulls in names this single-file parse cannot see). A `None`
/// result means "cannot prove the name is absent", so callers must not flag.
#[must_use]
pub fn declaration_file_exports(path: &Path) -> Option<FxHashSet<String>> {
    let source = std::fs::read_to_string(path).ok()?;
    let extract = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        extract_ts_oxc(&source, path)
    }))
    .ok()
    .flatten()?;
    if extract
        .exports
        .iter()
        .any(|e| e.kind == ExportKind::StarReExport)
    {
        return None;
    }
    Some(extract.exports.into_iter().map(|e| e.name).collect())
}

/// Bare npm package names a TypeScript declaration file (`.d.ts` and variants)
/// references — through an `import`/`import type`, an `export … from`
/// re-export, an inline `import('<pkg>')` type query, or a
/// `declare module '<pkg>'` augmentation. Declaration files are
/// excluded from the indexed set, so their package usage never reaches
/// `bare_specifiers`; rules that diff `package.json` against observed imports
/// (e.g. `unused-dependency`) call this to count a package whose only consumer
/// is a declaration file.
///
/// Specifiers are normalized to their package-name form (`@scope/pkg/sub` →
/// `@scope/pkg`, `lodash/fp` → `lodash`). Relative/absolute paths, URL imports,
/// and Node/Cloudflare built-ins are dropped — they never name a dependency.
/// Returns an empty set when the file is unreadable or fails to parse: a
/// missing reference can only cause a dependency to look unused, the
/// conservative direction for this rule.
#[must_use]
pub fn declaration_file_dependency_specifiers(path: &Path) -> FxHashSet<String> {
    use oxc_allocator::Allocator;
    use oxc_ast::AstKind;
    use oxc_ast::ast::TSModuleDeclarationName;
    use oxc_parser::Parser as OxcParser;

    let mut refs = FxHashSet::default();
    let Ok(source) = std::fs::read_to_string(path) else {
        return refs;
    };

    let collect = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let source_type = crate::oxc_helpers::source_type_for_path(path);
        let allocator = Allocator::default();
        let parse_ret = OxcParser::new(&allocator, &source, source_type).parse();
        let semantic = oxc_semantic::SemanticBuilder::new()
            .build(&parse_ret.program)
            .semantic;

        let mut found = FxHashSet::default();
        let mut record = |specifier: &str| {
            if !is_bare_specifier(specifier) {
                return;
            }
            let pkg = extract_package_name(specifier);
            if !pkg.is_empty() && !is_builtin_module(&pkg) {
                found.insert(pkg);
            }
        };
        for node in semantic.nodes().iter() {
            match node.kind() {
                AstKind::ImportDeclaration(import) => record(import.source.value.as_str()),
                AstKind::ExportNamedDeclaration(export) => {
                    if let Some(src) = &export.source {
                        record(src.value.as_str());
                    }
                }
                AstKind::ExportAllDeclaration(export) => record(export.source.value.as_str()),
                // Inline import-type query: `type X = import('pkg').Foo`. Common
                // in declaration files, which reference a dependency's types
                // without a top-level `import`.
                AstKind::TSImportType(import_type) => record(import_type.source.value.as_str()),
                // `declare module '<pkg>' { … }` augments the named package's
                // public types — a real use of that dependency.
                AstKind::TSModuleDeclaration(decl) => {
                    if let TSModuleDeclarationName::StringLiteral(name) = &decl.id {
                        record(name.value.as_str());
                    }
                }
                _ => {}
            }
        }
        found
    }));

    if let Ok(found) = collect {
        refs = found;
    }
    refs
}

fn oxc_extract_import(
    lines: &[usize],
    import: &oxc_ast::ast::ImportDeclaration,
    semantic: &oxc_semantic::Semantic,
    out: &mut Vec<ImportedSymbol>,
) {
    use oxc_ast::ast::ImportDeclarationSpecifier;

    let specifier = import.source.value.as_str().to_string();
    let line = oxc_line_at(lines, import.span.start as usize);
    let stmt_type_only = import.import_kind.is_type();

    // `import '...'` (side effect): `specifiers` is `None`. `import {} from '...'`
    // is `Some([])` and produces no symbols, like tree-sitter's empty clause.
    let Some(specifiers) = &import.specifiers else {
        out.push(ImportedSymbol {
            local_name: String::new(),
            imported_name: String::new(),
            kind: ImportKind::SideEffect,
            specifier,
            source_path: None,
            line,
            is_type_only: false,
            // A side-effect import runs the imported module at the importer's
            // module-evaluation time, so it is a runtime edge.
            is_runtime_value: true,
            is_dynamic: false,
        });
        return;
    };

    for spec in specifiers {
        match spec {
            ImportDeclarationSpecifier::ImportDefaultSpecifier(def) => {
                let is_runtime_value =
                    import_binding_is_runtime_value(def.local.symbol_id.get(), semantic);
                out.push(ImportedSymbol {
                    local_name: def.local.name.as_str().to_string(),
                    imported_name: "default".into(),
                    kind: ImportKind::Default,
                    specifier: specifier.clone(),
                    source_path: None,
                    line,
                    is_type_only: stmt_type_only,
                    is_runtime_value,
                    is_dynamic: false,
                });
            }
            ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                let is_runtime_value =
                    import_binding_is_runtime_value(ns.local.symbol_id.get(), semantic);
                out.push(ImportedSymbol {
                    local_name: ns.local.name.as_str().to_string(),
                    imported_name: "*".into(),
                    kind: ImportKind::Namespace,
                    specifier: specifier.clone(),
                    source_path: None,
                    line,
                    is_type_only: stmt_type_only,
                    is_runtime_value,
                    is_dynamic: false,
                });
            }
            ImportDeclarationSpecifier::ImportSpecifier(named) => {
                let local = named.local.name.as_str().to_string();
                // tree-sitter only sees `identifier` nodes; `import { "x" as y }`
                // exposes a single identifier (`y`), so imported == local there.
                let imported = named
                    .imported
                    .identifier_name()
                    .map_or_else(|| local.clone(), |id| id.as_str().to_string());
                let spec_type_only = stmt_type_only || named.import_kind.is_type();
                let is_runtime_value =
                    import_binding_is_runtime_value(named.local.symbol_id.get(), semantic);
                out.push(ImportedSymbol {
                    local_name: local,
                    imported_name: imported,
                    kind: ImportKind::Named,
                    specifier: specifier.clone(),
                    source_path: None,
                    line,
                    is_type_only: spec_type_only,
                    is_runtime_value,
                    is_dynamic: false,
                });
            }
        }
    }
}

/// True when the import binding `symbol_id` participates in the importer's
/// module-evaluation as a runtime value edge — i.e. it can pull in or read its
/// source module during top-level execution and so contribute a real
/// initialization cycle.
///
/// Returns `false` only when the binding is referenced AND every reference is
/// either erased (type position — annotations, type args, `extends`/`implements`,
/// `typeof X` queries) or deferred inside a function/arrow/method body. The ORM
/// bidirectional-relation pattern lands here: the import is used only as a
/// relation field type (erased) and inside a lazy decorator thunk
/// (`@ManyToOne(() => User)`) that runs after both modules finish evaluating, so
/// no value is read before initialization completes.
///
/// Returns `true` when the binding has at least one eager value read, OR when it
/// has no references at all (an unused value import still loads its module at
/// evaluation time), OR when scope info is missing (unresolved `symbol_id`) —
/// keeping the edge rather than silently dropping it.
fn import_binding_is_runtime_value(
    symbol_id: Option<oxc_semantic::SymbolId>,
    semantic: &oxc_semantic::Semantic,
) -> bool {
    let Some(symbol_id) = symbol_id else {
        return true;
    };
    let scoping = semantic.scoping();
    let nodes = semantic.nodes();
    let mut has_reference = false;
    for reference in scoping.get_resolved_references(symbol_id) {
        has_reference = true;
        if reference.is_value() && !reference_is_deferred(nodes, reference.node_id()) {
            return true;
        }
    }
    // No references → unused import that still loads its module at eval time:
    // keep the edge. Otherwise every reference was erased or deferred.
    !has_reference
}

/// True when `ref_node_id` sits inside a deferred execution body — a function
/// declaration, function/arrow expression, class method/getter/setter/
/// constructor, or instance field initializer — none of which run during the
/// importer's module evaluation. A non-IIFE function/arrow boundary defers the
/// reference; a static field initializer or static block runs at class-definition
/// (module-evaluation) time, so it is NOT deferred. A reference reached at the
/// program root with no intervening deferred boundary is a module-eval-time read.
fn reference_is_deferred(
    nodes: &oxc_semantic::AstNodes,
    ref_node_id: oxc_semantic::NodeId,
) -> bool {
    use oxc_ast::AstKind;
    for ancestor_id in nodes.ancestor_ids(ref_node_id) {
        match nodes.kind(ancestor_id) {
            AstKind::Function(_) | AstKind::ArrowFunctionExpression(_) => {
                return !crate::oxc_helpers::function_is_immediately_invoked(nodes, ancestor_id);
            }
            AstKind::MethodDefinition(_) => return true,
            AstKind::PropertyDefinition(prop) => return !prop.r#static,
            AstKind::StaticBlock(_) | AstKind::Program(_) => return false,
            _ => {}
        }
    }
    false
}

fn oxc_extract_export_named(
    lines: &[usize],
    export: &oxc_ast::ast::ExportNamedDeclaration,
    semantic: &oxc_semantic::Semantic,
    out: &mut Vec<ExportedSymbol>,
) {
    use oxc_ast::ast::{Declaration, TSModuleDeclarationName};

    let line = oxc_line_at(lines, export.span.start as usize);
    let reexport_source = export.source.as_ref().map(|s| s.value.as_str().to_string());

    // `export { a, b as c } [from '...']`
    if export.declaration.is_none() {
        let kind = if reexport_source.is_some() {
            ExportKind::ReExport
        } else {
            ExportKind::Named
        };
        for spec in &export.specifiers {
            // tree-sitter positional logic: `{ a }` => one identifier (a);
            // `{ b as c }` => two identifiers, exported name = c. A string-literal
            // alias is not an identifier in tree-sitter, so it falls back to local.
            let local = spec
                .local
                .identifier_name()
                .map(|id| id.as_str().to_string());
            // `export { x }` (no alias) has matching local/exported names; only
            // record `local_name` for `export { local as exported }`, matching
            // tree-sitter which exposes a single identifier in the unaliased case.
            let (name, local_name) = match spec.exported.identifier_name() {
                Some(exported) => {
                    let exported = exported.as_str().to_string();
                    let local_name = local.filter(|l| *l != exported);
                    (exported, local_name)
                }
                None => match local {
                    Some(id) => (id, None),
                    None => continue,
                },
            };
            out.push(ExportedSymbol {
                name,
                kind,
                line,
                reexport_source: reexport_source.clone(),
                params: Vec::new(),
                is_type_only: false,
                local_name,
                is_primitive_literal: false,
                is_vue_ref_factory: false,
                is_pinia_store_factory: false,
                is_vue_reactive_object: false,
                bound_positional_params: None,
                callable_member_bounds: Vec::new(),
                is_string_literal_const: false,
            });
        }
        return;
    }

    // `export function foo` / `export class Foo` / `export const …` /
    // `export type/interface/enum …`. Ambient `export declare const/class …`
    // are real named exports (importable by name), so they are indexed too.
    match export.declaration.as_ref().unwrap() {
        Declaration::FunctionDeclaration(func) => {
            // An overload signature is body-less and not `declare` — it is
            // paired with an implementation in the same file, so it is skipped
            // to avoid double-counting. An ambient `export declare function` is
            // also body-less but IS the export (no implementation accompanies
            // it), so `declare` body-less functions are still indexed.
            if (func.body.is_some() || func.declare)
                && let Some(id) = &func.id
            {
                out.push(ExportedSymbol {
                    name: id.name.as_str().to_string(),
                    kind: ExportKind::Named,
                    line,
                    reexport_source: None,
                    params: oxc_extract_params(func),
                    is_type_only: false,
                    local_name: None,
                    is_primitive_literal: false,
                    is_vue_ref_factory: false,
                    is_pinia_store_factory: false,
                    is_vue_reactive_object: false,
                    bound_positional_params: crate::oxc_helpers::bound_positional_params(
                        &func.params,
                    ),
                    callable_member_bounds: Vec::new(),
                    is_string_literal_const: false,
                });
            }
        }
        Declaration::ClassDeclaration(class) => {
            if let Some(id) = &class.id {
                out.push(ExportedSymbol {
                    name: id.name.as_str().to_string(),
                    kind: ExportKind::Named,
                    line,
                    reexport_source: None,
                    params: Vec::new(),
                    is_type_only: false,
                    local_name: None,
                    is_primitive_literal: false,
                    is_vue_ref_factory: false,
                    is_pinia_store_factory: false,
                    is_vue_reactive_object: false,
                    bound_positional_params: None,
                    callable_member_bounds: Vec::new(),
                    is_string_literal_const: false,
                });
            }
        }
        Declaration::VariableDeclaration(var) => {
            use oxc_ast::ast::{BindingPattern, Expression, VariableDeclarationKind};
            for decl in &var.declarations {
                // Parity with the tree-sitter extractor (`declarator_binds_primitive_literal`):
                // only a single plain-identifier binding initialized directly
                // with a string/number/boolean literal is a primitive-literal
                // export. A destructuring pattern, or a call/member/template/
                // compound initializer, is not.
                let is_primitive_literal = matches!(&decl.id, BindingPattern::BindingIdentifier(_))
                    && decl.init.as_ref().is_some_and(|init| {
                        matches!(
                            init,
                            Expression::StringLiteral(_)
                                | Expression::NumericLiteral(_)
                                | Expression::BooleanLiteral(_)
                        )
                    });
                // Parity with the tree-sitter `declarator_binds_call_to`: only a
                // single plain-identifier binding initialized directly with the
                // factory call carries the flag (`export const x = ref()`,
                // `export const useX = defineStore(…)`,
                // `export const store = reactive({…})`).
                let binds_factory_call = |factories: &'static [&'static str]| {
                    matches!(&decl.id, BindingPattern::BindingIdentifier(_))
                        && decl
                            .init
                            .as_ref()
                            .is_some_and(|init| oxc_init_is_call_to(init, factories))
                };
                let is_vue_ref_factory = binds_factory_call(crate::oxc_helpers::VUE_REF_FACTORIES);
                let is_pinia_store_factory =
                    binds_factory_call(&[crate::oxc_helpers::PINIA_STORE_FACTORY]);
                let is_vue_reactive_object =
                    binds_factory_call(crate::oxc_helpers::VUE_DEEP_REACTIVE_FACTORIES);
                // Parity with the tree-sitter `declarator_bound_positional_params`:
                // the positional-parameter bound of a binding initialized with an
                // arrow or function expression (`export const f = (x) => …`).
                let bound_positional_params = decl
                    .init
                    .as_ref()
                    .and_then(oxc_init_bound_positional_params);
                // The members of a factory object (`export const Node = { create(x) {…} }`,
                // or one whose declared type names them). Only a single-identifier
                // binding owns them; a destructuring pattern spreads several names
                // over one initializer.
                let callable_member_bounds =
                    match matches!(&decl.id, BindingPattern::BindingIdentifier(_)) {
                        true => oxc_declarator_callable_member_bounds(decl, semantic),
                        false => Vec::new(),
                    };
                // Parity with the same-file const-string predicate in
                // security_detect_non_literal_regexp: a single-identifier `const`
                // bound to a string literal or a substitution-free template literal.
                let is_string_literal_const = var.kind == VariableDeclarationKind::Const
                    && matches!(&decl.id, BindingPattern::BindingIdentifier(_))
                    && decl.init.as_ref().is_some_and(|init| match init {
                        Expression::StringLiteral(_) => true,
                        Expression::TemplateLiteral(tpl) => tpl.expressions.is_empty(),
                        _ => false,
                    });
                let mut names = Vec::new();
                oxc_collect_pattern_names(&decl.id, &mut names);
                for name in names {
                    out.push(ExportedSymbol {
                        name,
                        kind: ExportKind::Named,
                        line,
                        reexport_source: None,
                        params: Vec::new(),
                        is_type_only: false,
                        local_name: None,
                        is_primitive_literal,
                        is_vue_ref_factory,
                        is_pinia_store_factory,
                        is_vue_reactive_object,
                        bound_positional_params,
                        callable_member_bounds: callable_member_bounds.clone(),
                        is_string_literal_const,
                    });
                }
            }
        }
        Declaration::TSTypeAliasDeclaration(decl) => {
            out.push(ExportedSymbol {
                name: decl.id.name.as_str().to_string(),
                kind: ExportKind::Named,
                line,
                reexport_source: None,
                params: Vec::new(),
                is_type_only: true,
                local_name: None,
                is_primitive_literal: false,
                is_vue_ref_factory: false,
                is_pinia_store_factory: false,
                is_vue_reactive_object: false,
                bound_positional_params: None,
                callable_member_bounds: Vec::new(),
                is_string_literal_const: false,
            });
        }
        Declaration::TSInterfaceDeclaration(decl) => {
            out.push(ExportedSymbol {
                name: decl.id.name.as_str().to_string(),
                kind: ExportKind::Named,
                line,
                reexport_source: None,
                params: Vec::new(),
                is_type_only: true,
                local_name: None,
                is_primitive_literal: false,
                is_vue_ref_factory: false,
                is_pinia_store_factory: false,
                is_vue_reactive_object: false,
                bound_positional_params: None,
                callable_member_bounds: Vec::new(),
                is_string_literal_const: false,
            });
        }
        Declaration::TSEnumDeclaration(decl) => {
            out.push(ExportedSymbol {
                name: decl.id.name.as_str().to_string(),
                kind: ExportKind::Named,
                line,
                reexport_source: None,
                params: Vec::new(),
                is_type_only: false,
                local_name: None,
                is_primitive_literal: false,
                is_vue_ref_factory: false,
                is_pinia_store_factory: false,
                is_vue_reactive_object: false,
                bound_positional_params: None,
                callable_member_bounds: Vec::new(),
                is_string_literal_const: false,
            });
        }
        Declaration::TSModuleDeclaration(decl) => {
            // `export [declare] namespace Foo { … }` / `module Foo { … }` — an
            // identifier-named namespace is importable by name. String-literal
            // module names (`declare module '*.css'`) are not importable
            // bindings, so they are skipped.
            if let TSModuleDeclarationName::Identifier(id) = &decl.id {
                out.push(ExportedSymbol {
                    name: id.name.as_str().to_string(),
                    kind: ExportKind::Named,
                    line,
                    reexport_source: None,
                    params: Vec::new(),
                    is_type_only: false,
                    local_name: None,
                    is_primitive_literal: false,
                    is_vue_ref_factory: false,
                    is_pinia_store_factory: false,
                    is_vue_reactive_object: false,
                    bound_positional_params: None,
                    callable_member_bounds: Vec::new(),
                    is_string_literal_const: false,
                });
            }
        }
        _ => {}
    }
}

/// Record named exports declared via CommonJS assignment expressions:
///
/// - `module.exports = { a, b: … }` → each object-literal property key (`a`,
///   `b`) is a `Named` export.
/// - `exports.foo = …` / `module.exports.foo = …` → `foo` is a `Named` export.
/// - `module.exports = <non-enumerable>` (identifier, call, function, class,
///   `require(...)`, spread, …) → a single `OpaqueCjs` marker: the named-export
///   set cannot be enumerated, so consumers must skip verification.
///
/// Other assignment forms (locals, unrelated member writes) are ignored.
fn oxc_extract_cjs_export(
    lines: &[usize],
    assign: &oxc_ast::ast::AssignmentExpression,
    out: &mut Vec<ExportedSymbol>,
) {
    use oxc_ast::ast::{AssignmentTarget, Expression};

    let AssignmentTarget::StaticMemberExpression(member) = &assign.left else {
        return;
    };
    let line = oxc_line_at(lines, assign.span.start as usize);
    let push = |out: &mut Vec<ExportedSymbol>, name: String, kind: ExportKind| {
        out.push(ExportedSymbol {
            name,
            kind,
            line,
            reexport_source: None,
            params: Vec::new(),
            is_type_only: false,
            local_name: None,
            is_primitive_literal: false,
            is_vue_ref_factory: false,
            is_pinia_store_factory: false,
            is_vue_reactive_object: false,
            bound_positional_params: None,
            callable_member_bounds: Vec::new(),
            is_string_literal_const: false,
        });
    };

    // `module.exports = …`: object == `module`, property == `exports`.
    if member.property.name.as_str() == "exports"
        && matches!(&member.object, Expression::Identifier(id) if id.name.as_str() == "module")
    {
        match &assign.right {
            Expression::ObjectExpression(obj) => {
                for name in cjs_object_export_names(obj) {
                    push(out, name, ExportKind::Named);
                }
            }
            // A non-enumerable whole-module export (identifier, call, function,
            // class, `require(...)`, spread, …): names can't be listed
            // statically, so mark the module opaque rather than empty.
            _ => push(out, String::new(), ExportKind::OpaqueCjs),
        }
        return;
    }

    // `exports.foo = …` / `module.exports.foo = …` → `foo` is a named export.
    if is_cjs_exports_target(&member.object) {
        push(
            out,
            member.property.name.as_str().to_string(),
            ExportKind::Named,
        );
    }
}

/// True when `expr` is the CommonJS exports object on the LHS of a member
/// assignment: the bare global `exports`, or `module.exports`.
fn is_cjs_exports_target(expr: &oxc_ast::ast::Expression) -> bool {
    use oxc_ast::ast::Expression;
    match expr {
        Expression::Identifier(id) => id.name.as_str() == "exports",
        Expression::StaticMemberExpression(member) => {
            member.property.name.as_str() == "exports"
                && matches!(&member.object, Expression::Identifier(id) if id.name.as_str() == "module")
        }
        _ => false,
    }
}

/// Enumerable named-export keys of a `module.exports = { … }` object literal.
/// Shorthand (`{ a }`), explicit (`{ a: … }`), method, and accessor (`get a`,
/// `set a`) properties contribute their static key name; computed keys and
/// spreads contribute nothing. A complementary getter/setter pair for the same
/// key (`get a` + `set a`) is a single accessor property and contributes that
/// key only once.
fn cjs_object_export_names(obj: &oxc_ast::ast::ObjectExpression) -> Vec<String> {
    use oxc_ast::ast::{ObjectPropertyKind, PropertyKey, PropertyKind};
    let mut names = Vec::new();
    // Per static key: track whether a getter and a setter have already been
    // seen, so a `get x` + `set x` accessor pair collapses to one name while two
    // getters (or two setters, or get+init) of the same key still each count.
    let mut accessors_seen: FxHashMap<String, (bool, bool)> = FxHashMap::default();
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(prop) = prop else {
            continue;
        };
        if prop.computed {
            continue;
        }
        let key = match &prop.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str().to_string(),
            PropertyKey::StringLiteral(s) => s.value.as_str().to_string(),
            _ => continue,
        };
        match prop.kind {
            PropertyKind::Get | PropertyKind::Set => {
                let (seen_get, seen_set) =
                    accessors_seen.entry(key.clone()).or_insert((false, false));
                let same_kind_seen = if matches!(prop.kind, PropertyKind::Get) {
                    std::mem::replace(seen_get, true)
                } else {
                    std::mem::replace(seen_set, true)
                };
                let complement_seen = if matches!(prop.kind, PropertyKind::Get) {
                    *seen_set
                } else {
                    *seen_get
                };
                // Emit on the first accessor for this key (`complement_seen` is
                // false), or on a repeat of the same kind (`same_kind_seen` is a
                // genuine `get x` + `get x` / `set x` + `set x` redeclaration).
                // Suppress only the complementary accessor of an otherwise unseen
                // kind — the second half of a single `get x` + `set x` pair.
                if !complement_seen || same_kind_seen {
                    names.push(key);
                }
            }
            PropertyKind::Init => names.push(key),
        }
    }
    names
}

fn oxc_extract_export_all(
    lines: &[usize],
    export: &oxc_ast::ast::ExportAllDeclaration,
    out: &mut Vec<ExportedSymbol>,
) {
    let line = oxc_line_at(lines, export.span.start as usize);
    let reexport_source = export.source.value.as_str().to_string();

    // `export * as ns from '...'` (namespace re-export) creates a single named
    // export `ns`, not a wildcard. Only bare `export * from '...'` (no `as ns`)
    // re-exports every name and becomes a `StarReExport`.
    if let Some(exported) = export.exported.as_ref() {
        if let Some(name) = exported.identifier_name() {
            out.push(ExportedSymbol {
                name: name.as_str().to_string(),
                kind: ExportKind::ReExport,
                line,
                reexport_source: Some(reexport_source),
                params: Vec::new(),
                is_type_only: false,
                local_name: None,
                is_primitive_literal: false,
                is_vue_ref_factory: false,
                is_pinia_store_factory: false,
                is_vue_reactive_object: false,
                bound_positional_params: None,
                callable_member_bounds: Vec::new(),
                is_string_literal_const: false,
            });
        }
        // A string-literal namespace name (`export * as "ns"`) has no
        // `identifier_name`; it is unreachable as an identifier import, so it
        // contributes no enumerable named export.
        return;
    }
    out.push(ExportedSymbol {
        name: "*".into(),
        kind: ExportKind::StarReExport,
        line,
        reexport_source: Some(reexport_source),
        params: Vec::new(),
        is_type_only: false,
        local_name: None,
        is_primitive_literal: false,
        is_vue_ref_factory: false,
        is_pinia_store_factory: false,
        is_vue_reactive_object: false,
        bound_positional_params: None,
        callable_member_bounds: Vec::new(),
        is_string_literal_const: false,
    });
}

/// Function-declaration params whose pattern is a plain identifier — matches
/// tree-sitter `extract_params` (destructured / rest params are skipped).
fn oxc_extract_params(func: &oxc_ast::ast::Function) -> Vec<String> {
    use oxc_ast::ast::BindingPattern;
    let mut result = Vec::new();
    for item in &func.params.items {
        if let BindingPattern::BindingIdentifier(id) = &item.pattern {
            result.push(id.name.as_str().to_string());
        }
    }
    result
}

/// oxc equivalent of tree-sitter [`declarator_binds_call_to`]: true when `init`
/// is a direct call to one of `factories` whose callee is a plain identifier.
fn oxc_init_is_call_to(init: &oxc_ast::ast::Expression, factories: &[&str]) -> bool {
    use oxc_ast::ast::Expression;
    matches!(init, Expression::CallExpression(call) if matches!(&call.callee,
        Expression::Identifier(callee) if factories.contains(&callee.name.as_str())))
}

/// The positional-parameter bounds of a declarator's callable members, from the
/// declared object type when it names them (`const Node: NodeFactory = …`) and
/// otherwise from a direct object-literal initializer
/// (`const Node = { create(x) {…} }`). The annotation wins: it is the contract
/// the module publishes, and an initializer may be wrapped in a factory call
/// whose result this cannot see through.
fn oxc_declarator_callable_member_bounds(
    decl: &oxc_ast::ast::VariableDeclarator,
    semantic: &oxc_semantic::Semantic,
) -> Vec<(String, u8)> {
    use oxc_ast::ast::Expression;
    if let Some(ann) = decl.type_annotation.as_ref() {
        let from_type =
            crate::oxc_helpers::type_callable_member_bounds(&ann.type_annotation, semantic);
        if !from_type.is_empty() {
            return from_type;
        }
    }
    match decl.init.as_ref() {
        Some(Expression::ObjectExpression(object)) => {
            crate::oxc_helpers::object_literal_callable_member_bounds(object)
        }
        _ => Vec::new(),
    }
}

/// oxc equivalent of tree-sitter `declarator_bound_positional_params`: the
/// positional-parameter bound of `init` when it is an arrow or function
/// expression (see `oxc_helpers::bound_positional_params`), `None` for any other
/// initializer.
fn oxc_init_bound_positional_params(init: &oxc_ast::ast::Expression) -> Option<u8> {
    use oxc_ast::ast::Expression;
    match init {
        Expression::ArrowFunctionExpression(f) => {
            crate::oxc_helpers::bound_positional_params(&f.params)
        }
        Expression::FunctionExpression(f) => crate::oxc_helpers::bound_positional_params(&f.params),
        _ => None,
    }
}

/// oxc analogue of tree-sitter [`default_export_local_name`]: the local binding
/// name of a bare-identifier default export (`export default i18n` →
/// `Some("i18n")`). `None` for every other default value — a function/class
/// declaration, a literal, an object, a call, a member expression — which
/// introduces a fresh default distinct from any named binding.
fn oxc_default_export_local_name(
    decl: &oxc_ast::ast::ExportDefaultDeclarationKind,
) -> Option<String> {
    use oxc_ast::ast::ExportDefaultDeclarationKind;
    match decl {
        ExportDefaultDeclarationKind::Identifier(ident) => Some(ident.name.as_str().to_string()),
        _ => None,
    }
}

/// oxc analogue of tree-sitter [`default_export_bound_positional_params`]: the
/// positional-parameter bound of an `export default <value>` — a default
/// function declaration (`export default function (x) {}`), a directly-exported
/// arrow/function expression, or a bare identifier (`export default notEmpty`)
/// resolved to its module-local callable binding.
fn oxc_default_export_bound_positional_params(
    decl: &oxc_ast::ast::ExportDefaultDeclarationKind,
    semantic: &oxc_semantic::Semantic,
) -> Option<u8> {
    use oxc_ast::ast::ExportDefaultDeclarationKind;
    if let ExportDefaultDeclarationKind::FunctionDeclaration(func) = decl {
        return crate::oxc_helpers::bound_positional_params(&func.params);
    }
    decl.as_expression()
        .and_then(|expr| oxc_expr_bound_positional_params(expr, semantic))
}

/// oxc equivalent of tree-sitter [`default_export_identifier_bound_positional_params`]:
/// the positional-parameter bound of `expr` — a direct arrow/function expression
/// ([`oxc_init_bound_positional_params`]), or an identifier resolved through the
/// semantic model to a module-local `const`/`function` binding.
fn oxc_expr_bound_positional_params(
    expr: &oxc_ast::ast::Expression,
    semantic: &oxc_semantic::Semantic,
) -> Option<u8> {
    use oxc_ast::AstKind;
    use oxc_ast::ast::Expression;
    if let Some(bound) = oxc_init_bound_positional_params(expr) {
        return Some(bound);
    }
    let Expression::Identifier(ident) = expr else {
        return None;
    };
    let ref_id = ident.reference_id.get()?;
    let scoping = semantic.scoping();
    let sym_id = scoping.get_reference(ref_id).symbol_id()?;
    match semantic.nodes().kind(scoping.symbol_declaration(sym_id)) {
        AstKind::VariableDeclarator(decl) => decl
            .init
            .as_ref()
            .and_then(oxc_init_bound_positional_params),
        AstKind::Function(func) => crate::oxc_helpers::bound_positional_params(&func.params),
        _ => None,
    }
}

/// oxc equivalent of tree-sitter `collect_pattern_names` over a binding pattern.
fn oxc_collect_pattern_names(pattern: &oxc_ast::ast::BindingPattern, out: &mut Vec<String>) {
    use oxc_ast::ast::BindingPattern;
    match pattern {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str().to_string()),
        BindingPattern::ObjectPattern(obj) => {
            // `value` is the actual binding for both `{ a }` (shorthand) and
            // `{ a: local }` (pair). Rest comes last in source order.
            for prop in &obj.properties {
                oxc_collect_pattern_names(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                oxc_collect_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in arr.elements.iter().flatten() {
                oxc_collect_pattern_names(elem, out);
            }
            if let Some(rest) = &arr.rest {
                oxc_collect_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => {
            // `{ a = 1 }` / `[a = 1]` — the left side is the binding.
            oxc_collect_pattern_names(&assign.left, out);
        }
    }
}

fn oxc_extract_call_new(
    lines: &[usize],
    new_expr: &oxc_ast::ast::NewExpression,
    out: &mut Vec<LocalCall>,
) {
    oxc_push_call(
        lines,
        &new_expr.callee,
        &new_expr.arguments,
        new_expr.span.start as usize,
        new_expr.span.end as usize,
        CallKind::New,
        out,
    );
}

fn oxc_extract_call_call(
    lines: &[usize],
    call: &oxc_ast::ast::CallExpression,
    out: &mut Vec<LocalCall>,
) {
    oxc_push_call(
        lines,
        &call.callee,
        &call.arguments,
        call.span.start as usize,
        call.span.end as usize,
        CallKind::Call,
        out,
    );
}

/// Shared body for `new X(...)` / `X(...)`. Only fires when the callee is a
/// bare identifier; argument names are `Some` for plain identifiers, `None`
/// otherwise (spreads, member access, literals, …).
fn oxc_push_call(
    lines: &[usize],
    callee: &oxc_ast::ast::Expression,
    arguments: &[oxc_ast::ast::Argument],
    start: usize,
    end: usize,
    kind: CallKind,
    out: &mut Vec<LocalCall>,
) {
    use oxc_ast::ast::{Argument, Expression};

    let Expression::Identifier(id) = callee else {
        return;
    };
    let args = arguments
        .iter()
        .map(|arg| match arg {
            // tree-sitter parses `undefined` as its own node kind (not an
            // identifier), so it yields `None`; match that here.
            Argument::Identifier(id) if id.name.as_str() != "undefined" => {
                Some(id.name.as_str().to_string())
            }
            _ => None,
        })
        .collect();

    out.push(LocalCall {
        local_name: id.name.as_str().to_string(),
        line: oxc_line_at(lines, start),
        column: oxc_column_at(lines, start),
        byte_offset: start,
        byte_len: end - start,
        kind,
        args,
    });
}

fn oxc_extract_dynamic_import(
    lines: &[usize],
    import_expr: &oxc_ast::ast::ImportExpression,
    out: &mut Vec<ImportedSymbol>,
    dyn_dirs: &mut Vec<String>,
) {
    use oxc_ast::ast::Expression;
    // `import(\`./locales/${lang}\`)` — the path is computed at runtime, so it
    // names a directory rather than one file. Record the static directory prefix.
    if let Expression::TemplateLiteral(tpl) = &import_expr.source {
        if !tpl.expressions.is_empty()
            && let Some(first) = tpl.quasis.first()
            && let Some(dir) = template_static_dir(first.value.raw.as_str())
        {
            dyn_dirs.push(dir);
        }
        return;
    }
    let Expression::StringLiteral(lit) = &import_expr.source else {
        return;
    };
    let specifier = lit.value.as_str();
    if specifier.is_empty() {
        return;
    }
    out.push(ImportedSymbol {
        local_name: String::new(),
        imported_name: "*".into(),
        kind: ImportKind::Namespace,
        specifier: specifier.to_string(),
        source_path: None,
        line: oxc_line_at(lines, import_expr.span.start as usize),
        is_type_only: false,
        is_runtime_value: true,
        is_dynamic: true,
    });
}

fn oxc_extract_require(
    lines: &[usize],
    call: &oxc_ast::ast::CallExpression,
    out: &mut Vec<ImportedSymbol>,
) {
    use oxc_ast::ast::{Argument, Expression};
    let Expression::Identifier(callee) = &call.callee else {
        return;
    };
    if callee.name.as_str() != "require" {
        return;
    }
    let Some(first_arg) = call.arguments.first() else {
        return;
    };
    let Argument::StringLiteral(lit) = first_arg else {
        return;
    };
    let specifier = lit.value.as_str();
    if specifier.is_empty() {
        return;
    }
    out.push(ImportedSymbol {
        local_name: String::new(),
        imported_name: "*".into(),
        kind: ImportKind::Namespace,
        specifier: specifier.to_string(),
        source_path: None,
        line: oxc_line_at(lines, call.span.start as usize),
        is_type_only: false,
        is_runtime_value: true,
        is_dynamic: false,
    });
}

/// Capture `import.meta.glob(pattern)` / `import.meta.globEager(pattern)` glob
/// patterns from an oxc `CallExpression`. Vite's build-time glob import replaces
/// the call with a map of every project module matching `pattern` (relative to
/// the calling file), so the string-literal pattern(s) are collected here and
/// resolved to namespace-import edges in `ImportIndex::build`. A leading type
/// argument (`import.meta.glob<{ x: T }>('./x/*.ts')`) lives in
/// `call.type_arguments`, not `call.arguments`, so the first value argument is
/// the pattern. Both the single-string and array-of-strings argument forms are
/// handled, and the array form's patterns share the call's eagerness. Mirrors
/// [`extract_glob_import`].
fn oxc_extract_glob_import(
    lines: &[usize],
    call: &oxc_ast::ast::CallExpression,
    out: &mut Vec<GlobImport>,
) {
    use oxc_ast::ast::{Argument, ArrayExpressionElement, Expression};
    let Expression::StaticMemberExpression(member) = &call.callee else {
        return;
    };
    let prop = member.property.name.as_str();
    if prop != "glob" && prop != "globEager" {
        return;
    }
    // The object must be `import.meta` (a `MetaProperty`), never an arbitrary
    // `something.glob(...)`.
    if !matches!(&member.object, Expression::MetaProperty(_)) {
        return;
    }
    let Some(first) = call.arguments.first() else {
        return;
    };
    // `globEager` is eager by definition; `glob` only when its options say so.
    let is_eager = prop == "globEager"
        || call
            .arguments
            .get(1)
            .is_some_and(oxc_glob_options_are_eager);
    let line = oxc_line_at(lines, call.span.start as usize);
    match first {
        Argument::StringLiteral(lit) => {
            push_glob_pattern(lit.value.as_str(), line, is_eager, out);
        }
        Argument::ArrayExpression(arr) => {
            for el in &arr.elements {
                if let ArrayExpressionElement::StringLiteral(lit) = el {
                    push_glob_pattern(lit.value.as_str(), line, is_eager, out);
                }
            }
        }
        _ => {}
    }
}

/// `true` when an oxc `import.meta.glob` options argument sets `eager: true`.
/// Every other shape — a non-object argument, a missing or non-`true` `eager`, a
/// computed or shorthand key, a value the AST cannot resolve to the literal
/// `true` — leaves the glob lazy, which is both Vite's default and the
/// conservative direction for the deferred-edge consumers. Mirrors
/// [`glob_options_are_eager`].
fn oxc_glob_options_are_eager(options: &oxc_ast::ast::Argument) -> bool {
    use oxc_ast::ast::{Argument, Expression, ObjectPropertyKind, PropertyKey};
    let Argument::ObjectExpression(obj) = options else {
        return false;
    };
    obj.properties.iter().any(|prop| {
        let ObjectPropertyKind::ObjectProperty(prop) = prop else {
            return false;
        };
        // A computed key (`{ ['eager']: true }`) names no statically-known
        // property here, and its key parses as a plain `StringLiteral` — the
        // computed flag is the only thing that rejects it, as the tree-sitter
        // path's key match does.
        if prop.computed {
            return false;
        }
        let key_name = match &prop.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str(),
            PropertyKey::StringLiteral(lit) => lit.value.as_str(),
            _ => return false,
        };
        key_name == "eager" && matches!(&prop.value, Expression::BooleanLiteral(lit) if lit.value)
    })
}

/// Capture `import X = require("pkg")` (TypeScript CommonJS interop) as an
/// import edge for `pkg`. Skips the in-scope alias forms (`import X = Foo` /
/// `import X = Foo.Bar`), which reference an existing binding rather than a
/// module specifier.
fn oxc_extract_import_equals(
    lines: &[usize],
    import_eq: &oxc_ast::ast::TSImportEqualsDeclaration,
    out: &mut Vec<ImportedSymbol>,
) {
    use oxc_ast::ast::TSModuleReference;
    let TSModuleReference::ExternalModuleReference(ext) = &import_eq.module_reference else {
        return;
    };
    let specifier = ext.expression.value.as_str();
    if specifier.is_empty() {
        return;
    }
    out.push(ImportedSymbol {
        local_name: import_eq.id.name.as_str().to_string(),
        imported_name: "*".into(),
        kind: ImportKind::Namespace,
        specifier: specifier.to_string(),
        source_path: None,
        line: oxc_line_at(lines, import_eq.span.start as usize),
        is_type_only: import_eq.import_kind.is_type(),
        is_runtime_value: true,
        is_dynamic: false,
    });
}

/// Try to resolve a relative specifier (`./foo`, `../bar/baz`) into an
/// absolute path that appears in the input set. Bare specifiers and
/// non-resolving ones return `None`.
fn resolve_relative(
    importer: &Path,
    specifier: &str,
    known: &FxHashSet<PathBuf>,
) -> Option<PathBuf> {
    if !specifier.starts_with('.') {
        return None;
    }
    // Drop a build-tool query/hash suffix (`./checks.js?worker`, `./mod.ts#frag`):
    // the bundler consumes the directive at build time; only the bare path exists
    // on disk.
    let specifier = crate::rules::path_utils::strip_specifier_query(specifier);
    let base_dir = importer.parent()?;
    let target = base_dir.join(specifier);
    probe_path(&target, known).or_else(|| probe_decl_sibling(&target))
}

/// Resolve a template-literal dynamic-import directory prefix (`../locales`,
/// `./pages`) against `importer`'s directory into a canonical directory.
/// Falls back to lexical normalization when the directory does not exist on
/// disk (e.g. unit tests over synthetic paths). Returns `None` when the
/// importer has no parent.
fn resolve_dynamic_dir(importer: &Path, rel: &str) -> Option<PathBuf> {
    let base_dir = importer.parent()?;
    let joined = base_dir.join(rel);
    Some(std::fs::canonicalize(&joined).unwrap_or_else(|_| lexical_normalize(&joined)))
}

/// Resolve an `import.meta.glob` pattern declared in `importer` to the set of
/// indexed project files it matches. The pattern's leading literal segments (up
/// to the first glob metacharacter) fix a base directory, and the remaining `*`
/// / `**` segments are matched against each candidate's path relative to that
/// base. `literal_separator` keeps `*` within a single path segment while `**`
/// crosses segments — matching Vite's fast-glob semantics, so `./modules/*.ts`
/// matches the direct `.ts` children of `modules/` but not nested ones.
///
/// A relative pattern (`./modules/*.ts`) fixes its base under `importer`'s
/// parent; an alias-prefixed pattern (`@/directives/*.ts`) resolves its leading
/// segment through the same tsconfig-paths / framework aliases as static imports
/// (`@/directives` → `<root>/src/directives`). A bare / absolute pattern names
/// no configured alias and resolves to nothing.
fn resolve_glob_import_targets(
    importer: &Path,
    pattern: &str,
    known: &FxHashSet<PathBuf>,
    resolver: &OxcPathResolver,
) -> Vec<PathBuf> {
    use globset::GlobBuilder;
    let (static_prefix, remainder) = split_glob_pattern(pattern);
    // Relative patterns fix their base under the importer's directory; an
    // alias-prefixed pattern resolves its static prefix through the same alias
    // resolver as static imports. A bare specifier matches no alias and yields
    // no targets, leaving the pre-alias behaviour unchanged.
    let base = if pattern.starts_with('.') {
        let Some(base_dir) = importer.parent() else {
            return Vec::new();
        };
        base_dir.join(static_prefix)
    } else {
        let Some(dir) = resolver.resolve_alias_dir(importer, static_prefix) else {
            return Vec::new();
        };
        dir
    };
    // Canonicalize the base so it matches the canonical `known` paths even when a
    // directory in the static prefix is a symlink; fall back to lexical
    // normalization for synthetic paths that don't exist on disk (mirrors
    // `resolve_dynamic_dir`).
    let resolved_base = std::fs::canonicalize(&base).unwrap_or_else(|_| lexical_normalize(&base));
    let Ok(glob) = GlobBuilder::new(remainder).literal_separator(true).build() else {
        return Vec::new();
    };
    let matcher = glob.compile_matcher();
    known
        .iter()
        .filter(|candidate| {
            candidate
                .strip_prefix(&resolved_base)
                .is_ok_and(|rel| matcher.is_match(rel))
        })
        .cloned()
        .collect()
}

/// Split a relative glob into its static directory prefix (the leading segments
/// containing no glob metacharacter) and the glob remainder matched against a
/// candidate's path relative to that prefix. `./modules/*.ts` → (`./modules`,
/// `*.ts`); `../a/**/b.ts` → (`../a`, `**/b.ts`). A pattern whose first segment
/// already globs has no static directory, returned as `.`.
fn split_glob_pattern(pattern: &str) -> (&str, &str) {
    let mut last_sep: Option<usize> = None;
    for (i, b) in pattern.bytes().enumerate() {
        match b {
            b'*' | b'?' | b'[' | b'{' => break,
            b'/' => last_sep = Some(i),
            _ => {}
        }
    }
    match last_sep {
        Some(idx) => (&pattern[..idx], &pattern[idx + 1..]),
        None => (".", pattern),
    }
}

/// Probe an absolute path (without or with extension) against the known set,
/// trying bare, each TS/JS extension, and `index.*` variants.
/// Resolve `.`/`..` components purely lexically — no filesystem access, no
/// symlink resolution. Used as a fast pre-check against the canonical `known`
/// set before falling back to `std::fs::canonicalize`.
fn lexical_normalize(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut pb = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                pb.pop();
            }
            other => pb.push(other.as_os_str()),
        }
    }
    pb
}

/// TypeScript source extensions to try when an import specifier carries a
/// JS-family extension. TypeScript ESM (`"module": "NodeNext"` / `"ESNext"`)
/// requires writing the emitted `.js` extension in specifiers even when the
/// on-disk source is `.ts`, so `./checks.js` must resolve to `checks.ts`.
pub(crate) fn ts_counterpart_exts(ext: &str) -> &'static [&'static str] {
    match ext {
        "js" | "jsx" => &["ts", "tsx"],
        "mjs" => &["mts"],
        "cjs" => &["cts"],
        _ => &[],
    }
}

/// Non-script asset extensions (stylesheet, image, font, media). A specifier
/// carrying one of these names a real file-type suffix, not a strippable stem,
/// and is never in the indexed script set. `json`/`wasm`/`node` are
/// intentionally excluded — they can be legitimately resolved modules.
const ASSET_EXTS: &[&str] = &[
    "css", "less", "scss", "sass", "styl", "pcss", "png", "jpg", "jpeg", "gif", "svg", "webp",
    "avif", "woff", "woff2", "ttf", "eot", "otf", "mp4", "webm", "mp3", "wav",
];

/// True when `spec` names a non-script asset (stylesheet, image, font, media) by
/// extension — a side-effect asset load, not a module resolved to compiled code.
/// A Vite-style `?query`/`#hash` suffix (`./logo.svg?url`, `theme.css?inline`) is
/// stripped before reading the extension.
pub(crate) fn is_asset_specifier(spec: &str) -> bool {
    let path = spec.split(['?', '#']).next().unwrap_or(spec);
    let last_segment = path.rsplit('/').next().unwrap_or(path);
    last_segment
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ASSET_EXTS.contains(&ext))
}

/// True when `dir` is the root of a Nuxt project, signalled by a
/// `nuxt.config.{ts,js,mjs}` file in `dir`. Gating the synthetic `~/*` and
/// `@/*` aliases on this keeps a `~/...` or `@/...` import in a non-Nuxt
/// project unresolved, so it cannot mis-map to an unrelated project file.
fn is_nuxt_dir(dir: &Path) -> bool {
    ["nuxt.config.ts", "nuxt.config.js", "nuxt.config.mjs"]
        .iter()
        .any(|f| dir.join(f).is_file())
}

/// True when `dir` is the root of a Vite project, signalled by a
/// `vite.config.*` or `vitest.config.*` file in `dir`. Gating the synthetic
/// `@/*` → `<dir>/src/*` alias on this keeps an `@/...` import in a non-Vite
/// project unresolved, so it cannot mis-map to an unrelated project file.
fn is_vite_dir(dir: &Path) -> bool {
    [
        "vite.config.ts",
        "vite.config.js",
        "vite.config.mts",
        "vite.config.mjs",
        "vite.config.cts",
        "vite.config.cjs",
        "vitest.config.ts",
        "vitest.config.js",
        "vitest.config.mts",
        "vitest.config.mjs",
        "vitest.config.cts",
        "vitest.config.cjs",
    ]
    .iter()
    .any(|f| dir.join(f).is_file())
}

/// The project markers `OxcPathResolver::discover` reads in one directory.
struct DirProbe {
    has_tsconfig: bool,
    package: Option<crate::project::PackageJson>,
    is_nuxt: bool,
    is_vite: bool,
}

impl DirProbe {
    fn of(dir: &Path) -> Self {
        Self {
            has_tsconfig: dir.join("tsconfig.json").exists(),
            package: read_package_json(&dir.join("package.json")),
            is_nuxt: is_nuxt_dir(dir),
            is_vite: is_vite_dir(dir),
        }
    }
}

/// Parse a `package.json`, or `None` when the file is absent or unparseable.
fn read_package_json(manifest: &Path) -> Option<crate::project::PackageJson> {
    let raw = std::fs::read_to_string(manifest).ok()?;
    crate::project::PackageJson::parse(&raw)
}

/// Expand a `package.json` `imports` target into the alias-target path for `dir`.
/// The manifest-relative target (`./app/*`) is stripped of its leading `./` and
/// joined onto `dir`, preserving a trailing `*` so the wildcard alias machinery
/// substitutes the matched suffix (`#app/utils/x` → `<dir>/app/utils/x`).
fn subpath_import_target_path(dir: &Path, target: &str) -> PathBuf {
    let rel = target.strip_prefix("./").unwrap_or(target);
    dir.join(rel)
}

fn probe_path(raw: &Path, known: &FxHashSet<PathBuf>) -> Option<PathBuf> {
    const EXTS: &[&str] = &["ts", "tsx", "js", "jsx", "mts", "mjs", "cts", "cjs", "vue"];
    // Declaration-only directory entries. TypeScript resolves `import './dir'`
    // to `./dir/index.d.ts` when the directory holds only a declaration file.
    // These never appear in `known` (`.d.*` files are excluded from the scan
    // set), so they need an existence-only check rather than a `known` lookup.
    const INDEX_DECL_FILES: &[&str] = &["index.d.ts", "index.d.mts", "index.d.cts"];

    // Explicit .d.* imports: existence-only check, no `known` membership required.
    // .d.ts files are intentionally excluded from the scan set but are valid import targets.
    if raw.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        n.ends_with(".d.ts")
            || n.ends_with(".d.mts")
            || n.ends_with(".d.cts")
            || n.ends_with(".d.tsx")
    }) {
        return std::fs::canonicalize(raw).ok();
    }

    // A specifier carrying an explicit non-script asset extension resolves to no
    // module: return `None` rather than `with_extension`-substituting a TS/JS
    // extension below, which would fabricate a phantom edge to a script sibling
    // (`import "./index.less"` resolving to the sibling `./index.ts`). A synthetic
    // pseudo-extension that is part of the filename (`./cabinets_.$cabinetId`) is
    // not a real file-type suffix and is intentionally absent from `ASSET_EXTS`.
    if raw
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ASSET_EXTS.contains(&ext))
    {
        return None;
    }

    let known_ext = raw
        .extension()
        .and_then(|e| e.to_str())
        .filter(|ext| EXTS.contains(ext));

    // Fast pass: try every candidate the syscall pass below would, but resolve
    // it lexically and look it up in the in-memory `known` set. `raw` is built
    // from a canonical importer dir, so a normalized candidate present in
    // `known` is exactly what `canonicalize` would return — and candidates are
    // tried in the same priority order, so the result is identical. Anything
    // reachable only through a symlink misses here and falls to the syscall
    // pass, preserving behavior.
    if let Some(ext) = known_ext {
        let n = lexical_normalize(raw);
        if known.contains(&n) {
            return Some(n);
        }
        for ts_ext in ts_counterpart_exts(ext) {
            let n = lexical_normalize(&raw.with_extension(ts_ext));
            if known.contains(&n) {
                return Some(n);
            }
        }
    } else {
        if raw.extension().is_some()
            && let Some(raw_str) = raw.to_str()
        {
            for ext in EXTS {
                let n = lexical_normalize(&PathBuf::from(format!("{raw_str}.{ext}")));
                if known.contains(&n) {
                    return Some(n);
                }
            }
        }
        for ext in EXTS {
            let n = lexical_normalize(&raw.with_extension(ext));
            if known.contains(&n) {
                return Some(n);
            }
        }
        for ext in EXTS {
            let n = lexical_normalize(&raw.join(format!("index.{ext}")));
            if known.contains(&n) {
                return Some(n);
            }
        }
    }

    if let Some(ext) = known_ext {
        if let Ok(c) = std::fs::canonicalize(raw)
            && known.contains(&c)
        {
            return Some(c);
        }
        for ts_ext in ts_counterpart_exts(ext) {
            if let Ok(c) = std::fs::canonicalize(raw.with_extension(ts_ext))
                && known.contains(&c)
            {
                return Some(c);
            }
        }
        return None;
    }

    // When the raw path already ends with an unknown "extension" component
    // (e.g., `$cabinetId` in TanStack Router filenames like
    // `cabinets_.$cabinetId`), `with_extension` would replace that segment
    // and produce the wrong candidate (`cabinets_.tsx`).  Try appending the
    // TS/JS extension to the full path first so that `./cabinets_.$cabinetId`
    // resolves to `cabinets_.$cabinetId.tsx`.
    let has_unknown_ext = raw.extension().is_some();
    if has_unknown_ext {
        for ext in EXTS {
            if let Some(raw_str) = raw.to_str() {
                let candidate = PathBuf::from(format!("{raw_str}.{ext}"));
                if let Ok(c) = std::fs::canonicalize(&candidate)
                    && known.contains(&c)
                {
                    return Some(c);
                }
            }
        }
    }

    for ext in EXTS {
        let candidate = raw.with_extension(ext);
        if let Ok(c) = std::fs::canonicalize(&candidate)
            && known.contains(&c)
        {
            return Some(c);
        }
    }
    for ext in EXTS {
        let candidate = raw.join(format!("index.{ext}"));
        if let Ok(c) = std::fs::canonicalize(&candidate)
            && known.contains(&c)
        {
            return Some(c);
        }
    }
    // Declaration-only directory: `./dir` → `./dir/index.d.ts`. Existence-only,
    // since `.d.*` files are not in `known`.
    for decl in INDEX_DECL_FILES {
        if let Ok(c) = std::fs::canonicalize(raw.join(decl)) {
            return Some(c);
        }
    }
    None
}

/// Resolve an extensionless import target to its declaration-file sibling
/// (`./types` → `./types.d.ts`, `.d.mts`, or `.d.cts`). TypeScript resolves a
/// bare specifier to a declaration-only sibling when no source file exists.
/// Existence-only, since `.d.*` files are excluded from the indexed `known` set.
/// Applies to relative and tsconfig-alias specifiers, which name a concrete
/// target; package resolution (`main`/`types`) is handled by the resolver, so
/// this is not used there.
fn probe_decl_sibling(raw: &Path) -> Option<PathBuf> {
    const DECL_EXTS: &[&str] = &[".d.ts", ".d.mts", ".d.cts"];
    let raw_str = raw.to_str()?;
    DECL_EXTS
        .iter()
        .find_map(|decl| std::fs::canonicalize(PathBuf::from(format!("{raw_str}{decl}"))).ok())
}

/// Try to resolve a specifier into an absolute path that appears in the input
/// set. Relative specifiers (`./foo`) take a fast in-memory path through
/// [`resolve_relative`]; bare and aliased specifiers are delegated to
/// [`OxcPathResolver`], which handles tsconfig `paths`, `baseUrl`, package
/// `exports`, and `node_modules` walking.
fn resolve_specifier(
    importer: &Path,
    specifier: &str,
    known: &FxHashSet<PathBuf>,
    resolver: &OxcPathResolver,
) -> Option<PathBuf> {
    if specifier.starts_with('.') {
        return resolve_relative(importer, specifier, known);
    }
    resolver.resolve(importer, specifier, known)
}

/// Resolver for TS/JS module specifiers. Discovers every `tsconfig.json`
/// reachable from the indexed files, reads its `paths` mappings, and
/// resolves path aliases (`@/*`, `~/*`, …) in-process. Non-alias bare
/// specifiers fall through to `oxc_resolver` for `node_modules` lookup.
#[derive(Debug, Default)]
struct OxcPathResolver {
    /// (tsconfig_dir, path_aliases, oxc_resolver) sorted longest-path-first.
    resolvers: Vec<TsconfigResolver>,
    fallback: Option<Resolver>,
    /// Workspace member package `name` → directory of its `package.json`,
    /// sorted longest-name-first so a scoped name (`@scope/pkg`) is tried before
    /// a shorter prefix. Lets a bare specifier that names a workspace sibling
    /// (`import x from "motion-utils"`) resolve to that package's on-disk source
    /// entry — the published `main`/`exports` point at compiled `dist/` output
    /// that is not in the indexed source set, so oxc resolution alone would
    /// leave the sibling's source files unreferenced.
    workspace_packages: Vec<(String, PathBuf)>,
}

#[derive(Debug)]
struct TsconfigResolver {
    dir: PathBuf,
    aliases: Vec<(String, Vec<PathBuf>)>,
    oxc: Resolver,
}

impl OxcPathResolver {
    fn discover(known_paths: &FxHashSet<PathBuf>) -> Self {
        let mut tsconfig_dirs: FxHashMap<PathBuf, PathBuf> = FxHashMap::default();
        // Directories that are the root of a Nuxt project. Their `~/*` and `@/*`
        // aliases are synthesized below, independent of a checked-in
        // `tsconfig.json`.
        let mut nuxt_dirs: FxHashSet<PathBuf> = FxHashSet::default();
        // Directories that are the root of a Vite project. Their `@/*` →
        // `<dir>/src/*` alias is synthesized below, independent of a checked-in
        // `tsconfig.json`.
        let mut vite_dirs: FxHashSet<PathBuf> = FxHashSet::default();
        // Workspace member name → its manifest directory. Built from every
        // named `package.json` reachable above an indexed file.
        let mut workspace_packages: FxHashMap<String, PathBuf> = FxHashMap::default();
        // Directory of a `package.json` declaring a non-empty `imports` field →
        // its `(key, manifest-relative target)` pairs. The `#`-prefixed subpath
        // aliases are synthesized below from these, so they resolve even when the
        // dir's `tsconfig.json` `extends` an absent package and oxc resolution
        // (which would otherwise handle `imports`) fails for the whole scope.
        let mut subpath_import_dirs: FxHashMap<PathBuf, Vec<(String, String)>> =
            FxHashMap::default();

        // Every ancestor dir of an indexed file once, in walk order. The probes
        // are independent syscalls; folding them in walk order keeps the
        // first-wins choice between same-name packages.
        let mut seen_dirs: FxHashSet<&Path> = FxHashSet::default();
        let mut dirs: Vec<&Path> = Vec::new();
        for path in known_paths {
            let mut dir = path.parent();
            while let Some(current) = dir {
                if !seen_dirs.insert(current) {
                    break;
                }
                dirs.push(current);
                dir = current.parent();
            }
        }
        let probes: Vec<DirProbe> = dirs.par_iter().map(|dir| DirProbe::of(dir)).collect();
        for (dir, probe) in dirs.into_iter().zip(probes) {
            if probe.has_tsconfig {
                tsconfig_dirs.insert(dir.to_path_buf(), dir.join("tsconfig.json"));
            }
            if let Some(pkg) = probe.package {
                if let Some(name) = pkg.name {
                    workspace_packages
                        .entry(name)
                        .or_insert_with(|| dir.to_path_buf());
                }
                if !pkg.subpath_import_targets.is_empty() {
                    subpath_import_dirs.insert(dir.to_path_buf(), pkg.subpath_import_targets);
                }
            }
            if probe.is_nuxt {
                nuxt_dirs.insert(dir.to_path_buf());
            }
            if probe.is_vite {
                vite_dirs.insert(dir.to_path_buf());
            }
        }

        // Longest name first so `@scope/pkg` wins over a `@scope` prefix when a
        // specifier could match either.
        let mut workspace_packages: Vec<(String, PathBuf)> =
            workspace_packages.into_iter().collect();
        workspace_packages.sort_by_key(|p| std::cmp::Reverse(p.0.len()));

        let mut resolvers: Vec<TsconfigResolver> = tsconfig_dirs
            .into_iter()
            .map(|(dir, tsconfig_path)| {
                let aliases = Self::aliases_for_dir(
                    &dir,
                    Some(&tsconfig_path),
                    &nuxt_dirs,
                    &vite_dirs,
                    &subpath_import_dirs,
                );
                let oxc = Self::make_oxc(Some(tsconfig_path));
                TsconfigResolver { dir, aliases, oxc }
            })
            .collect();

        // Project roots that carry an in-process synthetic alias but no
        // checked-in `tsconfig.json` still need a resolver entry: `~/*` and
        // `@/*` for Nuxt, `@/*` → `src/*` for Vite, and `#`-subpath imports from
        // `package.json`. A Nuxt root's `~/`/`@/` aliases live in the gitignored
        // `.nuxt/tsconfig.json`; a plain Vite Vue/React app commonly declares
        // `@` only in `vite.config.*` with no `tsconfig` `paths` mirror; and a
        // `package.json` with an `imports` field need not have a sibling
        // `tsconfig.json` at all.
        let synthetic_dirs: FxHashSet<&PathBuf> = nuxt_dirs
            .iter()
            .chain(vite_dirs.iter())
            .chain(subpath_import_dirs.keys())
            .collect();
        for dir in synthetic_dirs {
            if resolvers.iter().any(|r| &r.dir == dir) {
                continue;
            }
            let aliases =
                Self::aliases_for_dir(dir, None, &nuxt_dirs, &vite_dirs, &subpath_import_dirs);
            let oxc = Self::make_oxc(None);
            resolvers.push(TsconfigResolver {
                dir: dir.clone(),
                aliases,
                oxc,
            });
        }

        resolvers.sort_by_key(|r| std::cmp::Reverse(r.dir.as_os_str().len()));

        let fallback = Some(Self::make_oxc(None));

        Self {
            resolvers,
            fallback,
            workspace_packages,
        }
    }

    /// Path aliases active for `dir`: the tsconfig `paths` (when `tsconfig_path`
    /// is present) plus framework-synthetic mappings:
    ///
    /// - Nuxt root: `~/*` and `@/*` → `<dir>/*`. Nuxt maps both built-in
    ///   aliases to `srcDir` (its default, the project root), but declares them
    ///   only in the generated `.nuxt/tsconfig.json` (gitignored, absent in a
    ///   fresh clone); since alias reading does not follow `extends`, the
    ///   mappings are reconstructed here. A project that overrides `srcDir`
    ///   only loses resolution for those imports (no wrong edge), since the
    ///   alias wins only when its expansion names an indexed file. They are
    ///   appended after the tsconfig `paths`, so an explicit `~/*`/`@/*` entry
    ///   in the checked-in `tsconfig.json` is matched first and these stay a
    ///   fallback.
    /// - Vite root: `@/*` → `<dir>/src/*`. The create-vue scaffold maps `@` to
    ///   `<dir>/src` in `vite.config.*`, a convention Vite Vue/React apps use
    ///   pervasively without mirroring it in a `tsconfig`/`jsconfig` `paths`
    ///   entry. Synthesized only when no `@/*` alias is already registered, so
    ///   an explicit tsconfig `@/*` and the Nuxt `@/*` → `<dir>/*` mapping
    ///   (pushed just above for a Nuxt root) both take precedence. The alias
    ///   wins only when its expansion names an indexed source file, so a
    ///   project that maps `@` elsewhere just loses resolution for those
    ///   imports (no wrong edge).
    /// - `package.json` `imports`: each `#`-prefixed key maps to its
    ///   manifest-relative target, e.g. `"#app/*": "./app/*"` →
    ///   `#app/*` → `<dir>/app/*`. A `#`-specifier with no matching key stays
    ///   unresolved (no spurious edge), as does an alias whose expansion names
    ///   no indexed file.
    fn aliases_for_dir(
        dir: &Path,
        tsconfig_path: Option<&Path>,
        nuxt_dirs: &FxHashSet<PathBuf>,
        vite_dirs: &FxHashSet<PathBuf>,
        subpath_import_dirs: &FxHashMap<PathBuf, Vec<(String, String)>>,
    ) -> Vec<(String, Vec<PathBuf>)> {
        let mut aliases = tsconfig_path
            .map(|p| Self::read_path_aliases(dir, p))
            .unwrap_or_default();
        if nuxt_dirs.contains(dir) {
            aliases.push(("~/*".to_string(), vec![dir.join("*")]));
            aliases.push(("@/*".to_string(), vec![dir.join("*")]));
        }
        // Vite `@/*` → `<dir>/src/*`, but only when nothing has already
        // registered `@/*`: an explicit tsconfig `@/*` (read above) and the
        // Nuxt `@/*` → `<dir>/*` mapping (pushed just above) both take
        // precedence, so this never redirects them.
        if vite_dirs.contains(dir) && !aliases.iter().any(|(pattern, _)| pattern == "@/*") {
            aliases.push(("@/*".to_string(), vec![dir.join("src").join("*")]));
        }
        if let Some(targets) = subpath_import_dirs.get(dir) {
            for (key, target) in targets {
                aliases.push((key.clone(), vec![subpath_import_target_path(dir, target)]));
            }
        }
        aliases
    }

    fn read_path_aliases(tsconfig_dir: &Path, tsconfig_path: &Path) -> Vec<(String, Vec<PathBuf>)> {
        Self::read_path_aliases_rec(tsconfig_dir, tsconfig_path, 0)
    }

    /// `read_path_aliases`, depth-bounded so following project `references` (and
    /// a referenced config's own `references`) can never loop. Shares
    /// `Tsconfig::load`'s `extends`/`references` recursion bound
    /// ([`crate::project::TSCONFIG_MAX_DEPTH`]).
    fn read_path_aliases_rec(
        tsconfig_dir: &Path,
        tsconfig_path: &Path,
        depth: u8,
    ) -> Vec<(String, Vec<PathBuf>)> {
        if depth >= crate::project::TSCONFIG_MAX_DEPTH {
            return Vec::new();
        }
        let raw = match std::fs::read_to_string(tsconfig_path) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        // parse (not load_file) intentionally: extends-inherited paths
        // would be resolved relative to the child dir, not the parent's.
        // Each tsconfig in the tree gets its own resolver entry, so
        // parent-defined aliases are handled by the parent's entry.
        let tsconfig = match crate::project::Tsconfig::parse(&raw) {
            Some(t) => t,
            None => return Vec::new(),
        };
        let base = tsconfig
            .base_url
            .as_ref()
            .map(|b| tsconfig_dir.join(b))
            .unwrap_or_else(|| tsconfig_dir.to_path_buf());

        let mut aliases: Vec<(String, Vec<PathBuf>)> = tsconfig
            .paths
            .into_iter()
            .map(|(pattern, targets)| {
                let resolved_targets: Vec<PathBuf> =
                    targets.into_iter().map(|t| base.join(t)).collect();
                (pattern, resolved_targets)
            })
            .collect();

        // Project references are separate compilation units, not inheritance: a
        // create-vue "solution-style" root (`{ files: [], references: [...] }`)
        // carries no `paths` of its own — the `@/*` alias lives in the referenced
        // `tsconfig.app.json`. Union each referenced config's aliases in,
        // resolved against THAT config's own dir/`baseUrl` (matching how
        // TypeScript assigns a source file to its owning project). The referrer's
        // own aliases win on key collision; a missing/unreadable reference is
        // skipped, not fatal.
        for reference in crate::project::tsconfig_reference_paths(&raw) {
            let ref_path = crate::project::resolve_reference(tsconfig_path, &reference);
            let Some(ref_dir) = ref_path.parent() else {
                continue;
            };
            for (pattern, targets) in Self::read_path_aliases_rec(ref_dir, &ref_path, depth + 1) {
                if aliases.iter().any(|(existing, _)| existing == &pattern) {
                    continue;
                }
                aliases.push((pattern, targets));
            }
        }

        aliases
    }

    fn make_oxc(tsconfig_path: Option<PathBuf>) -> Resolver {
        let options = ResolveOptions {
            extensions: vec![
                ".ts".into(),
                ".tsx".into(),
                ".js".into(),
                ".jsx".into(),
                ".mts".into(),
                ".mjs".into(),
                ".cts".into(),
                ".cjs".into(),
                ".vue".into(),
            ],
            condition_names: vec![
                "import".into(),
                "require".into(),
                "node".into(),
                "default".into(),
            ],
            tsconfig: tsconfig_path.map(|p| {
                TsconfigDiscovery::Manual(TsconfigOptions {
                    config_file: p,
                    references: TsconfigReferences::Auto,
                })
            }),
            ..Default::default()
        };
        Resolver::new(options)
    }

    fn resolve(
        &self,
        importer: &Path,
        specifier: &str,
        known: &FxHashSet<PathBuf>,
    ) -> Option<PathBuf> {
        let entry = self.resolvers.iter().find(|e| importer.starts_with(&e.dir));

        // Try tsconfig path aliases first.
        if let Some(e) = entry
            && let Some(resolved) = Self::resolve_alias(specifier, &e.aliases, known)
        {
            return Some(resolved);
        }

        // Cross-package workspace import by name: a bare specifier whose head is
        // a sibling package's `name` resolves to that package's on-disk source,
        // not its published `dist/` entry (which oxc would find but isn't in the
        // indexed source set).
        if let Some(resolved) = self.resolve_workspace_package(specifier, known) {
            return Some(resolved);
        }

        // Fall through to oxc_resolver for node_modules / other resolution.
        let oxc = entry.map(|e| &e.oxc).or(self.fallback.as_ref())?;
        let importer_dir = importer.parent()?;
        // oxc's default `symlinks: true` already returns the real path.
        let canonical = oxc.resolve(importer_dir, specifier).ok()?.into_path_buf();
        known.contains(&canonical).then_some(canonical)
    }

    /// Resolve a bare specifier that names a workspace sibling package to its
    /// on-disk source entry. `motion-utils` → `<pkg-dir>/src/index.ts`;
    /// `@scope/pkg/foo/bar` → the source file under `<pkg-dir>` for subpath
    /// `foo/bar`. Returns `None` when the specifier matches no member or no
    /// candidate source file exists in the indexed set.
    fn resolve_workspace_package(
        &self,
        specifier: &str,
        known: &FxHashSet<PathBuf>,
    ) -> Option<PathBuf> {
        for (name, dir) in &self.workspace_packages {
            let subpath = if specifier == name {
                ""
            } else if let Some(rest) = specifier
                .strip_prefix(name)
                .and_then(|r| r.strip_prefix('/'))
            {
                rest
            } else {
                continue;
            };

            // Bare package name → the package's source index. A subpath →
            // that path under the package dir (with or without a `src/` root).
            let candidates: Vec<PathBuf> = if subpath.is_empty() {
                vec![dir.join("src").join("index"), dir.join("index")]
            } else {
                vec![dir.join("src").join(subpath), dir.join(subpath)]
            };
            for candidate in candidates {
                if let Some(resolved) = probe_path(&candidate, known) {
                    return Some(resolved);
                }
            }
        }
        None
    }

    fn resolve_alias(
        specifier: &str,
        aliases: &[(String, Vec<PathBuf>)],
        known: &FxHashSet<PathBuf>,
    ) -> Option<PathBuf> {
        Self::expand_alias_targets(specifier, aliases).find_map(|expanded| {
            probe_path(&expanded, known).or_else(|| probe_decl_sibling(&expanded))
        })
    }

    /// Resolve the static directory prefix of an alias-prefixed
    /// `import.meta.glob` pattern (`@/directives`) to its on-disk base directory
    /// (`<root>/src/directives`) through the same tsconfig-paths / framework
    /// aliases as static-import resolution, so a glob's matched files are treated
    /// as consumed exactly like the relative-pattern case. Returns the first
    /// alias whose expansion is an existing directory (mirroring how
    /// [`Self::resolve_alias`] selects the first alias whose expansion names a
    /// real file); `None` when no alias maps the prefix to a directory.
    fn resolve_alias_dir(&self, importer: &Path, prefix: &str) -> Option<PathBuf> {
        let entry = self
            .resolvers
            .iter()
            .find(|e| importer.starts_with(&e.dir))?;
        Self::expand_alias_targets(prefix, &entry.aliases).find(|dir| dir.is_dir())
    }

    /// Expand `specifier` against each alias pattern in order, yielding the
    /// target path with the matched wildcard suffix substituted in (`@/x` against
    /// `@/*` → `<root>/src/*` yields `<root>/src/x`). No filesystem probing: the
    /// caller decides whether the expansion should name a file (static import) or
    /// a base directory (glob-import pattern).
    fn expand_alias_targets<'a>(
        specifier: &'a str,
        aliases: &'a [(String, Vec<PathBuf>)],
    ) -> impl Iterator<Item = PathBuf> + 'a {
        aliases
            .iter()
            .filter_map(move |(pattern, targets)| {
                let suffix = if let Some(prefix) = pattern.strip_suffix('*') {
                    specifier.strip_prefix(prefix)?
                } else if pattern == specifier {
                    ""
                } else {
                    return None;
                };
                Some(targets.iter().map(move |target| {
                    let target_str = target.to_string_lossy();
                    if let Some(base) = target_str.strip_suffix('*') {
                        PathBuf::from(format!("{base}{suffix}"))
                    } else {
                        target.clone()
                    }
                }))
            })
            .flatten()
    }
}

// -------------------------- Rust extraction --------------------------

/// Walk a parsed Rust source file and collect `pub` item exports, `use`
/// declaration imports, and the names of file-backed submodules declared via
/// `mod foo;` (the third tuple element). The specifier on Rust imports is the
/// full path as written (e.g. `crate::a::b::Sym`); resolution to a file path
/// happens in a separate pass using `RustModuleGraph`.
fn extract_rust(
    tree: &tree_sitter::Tree,
    source: &[u8],
) -> (Vec<ExportedSymbol>, Vec<ImportedSymbol>, Vec<ModDecl>, bool) {
    let mut exports = Vec::new();
    let mut imports = Vec::new();
    let mut mod_decls = Vec::new();
    let mut declares_opaque_mods = false;
    walk_tree(tree, |node| match node.kind() {
        "function_item" | "struct_item" | "enum_item" | "trait_item" | "type_item"
        | "const_item" | "static_item" => extract_rust_item(node, source, &mut exports),
        "mod_item" => {
            extract_rust_item(node, source, &mut exports);
            // A file-backed `mod foo;` (no inline `{ … }` body) pulls
            // `foo.rs` / `foo/mod.rs` into the crate. Record its name —
            // including private `mod` — so reachability can follow the module
            // tree, independent of whether the module is `pub` (exported).
            if node.child_by_field_name("body").is_none()
                && let Some(name) = rust_item_name(node, source)
            {
                let path = mod_path_attribute(node, source);
                mod_decls.push(ModDecl { name, path });
            }
        }
        "use_declaration" => extract_rust_use(node, source, &mut exports, &mut imports),
        "macro_invocation" => {
            declares_opaque_mods |= macro_may_declare_mods(node, source);
        }
        _ => {}
    });
    (exports, imports, mod_decls, declares_opaque_mods)
}

/// True for an item-level `include!`, or an item-level macro (`cfg_if!`, …)
/// whose token tree holds a `mod foo;`.
fn macro_may_declare_mods(node: tree_sitter::Node, source: &[u8]) -> bool {
    // `include!(…);` at item level parses as an expression statement.
    let container = node.parent().map(|p| match p.kind() {
        "expression_statement" => p.parent(),
        _ => Some(p),
    });
    let at_item_level = container
        .flatten()
        .is_some_and(|p| matches!(p.kind(), "source_file" | "declaration_list"));
    let Ok(text) = node.utf8_text(source) else {
        return false;
    };
    at_item_level && (text.starts_with("include!") || text_declares_mod(text))
}

/// True when `text` holds `mod <ident>;` as tokens.
fn text_declares_mod(text: &str) -> bool {
    text.match_indices("mod").any(|(at, _)| {
        let before_is_boundary = !text[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_');
        let rest = &text[at + 3..];
        let name = rest.trim_start();
        let ident_len = name
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(name.len());
        before_is_boundary
            && rest.len() > name.len()
            && ident_len > 0
            && name[ident_len..].trim_start().starts_with(';')
    })
}

/// A file-backed `mod foo;` declaration.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ModDecl {
    name: String,
    /// `#[path = "…"]`, relative to the declaring file's directory.
    path: Option<String>,
}

/// The literal of a `#[path = "…"]` outer attribute on `mod_item`. A path set
/// through `cfg_attr` is not read: that module stays unresolved.
fn mod_path_attribute(mod_item: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let mut sibling = mod_item.prev_named_sibling();
    while let Some(node) = sibling {
        match node.kind() {
            "attribute_item" => {
                let text = node.utf8_text(source).ok()?;
                let value = text
                    .strip_prefix("#[")
                    .and_then(|t| t.strip_suffix(']'))
                    .and_then(|t| t.trim().strip_prefix("path"))
                    .and_then(|t| t.trim_start().strip_prefix('='))
                    .and_then(|t| t.trim().strip_prefix('"'))
                    .and_then(|t| t.strip_suffix('"'));
                if let Some(value) = value {
                    return Some(value.to_owned());
                }
            }
            "line_comment" | "block_comment" => {}
            _ => return None,
        }
        sibling = node.prev_named_sibling();
    }
    None
}

/// Emit an export for a `pub`-qualified item. Non-`pub` items are ignored —
/// they aren't reachable across modules. `pub(crate)` / `pub(super)` are
/// treated like `pub` here: the index answers "can this be referenced from
/// another file?", not Rust's full visibility lattice.
fn extract_rust_item(node: Node, source: &[u8], out: &mut Vec<ExportedSymbol>) {
    if !rust_has_pub(node) {
        return;
    }
    let Some(name) = rust_item_name(node, source) else {
        return;
    };
    let kind = if node.kind() == "mod_item" {
        ExportKind::Module
    } else {
        ExportKind::Named
    };
    out.push(ExportedSymbol {
        name,
        kind,
        line: node.start_position().row + 1,
        reexport_source: None,
        params: Vec::new(),
        is_type_only: false,
        local_name: None,
        is_primitive_literal: false,
        is_vue_ref_factory: false,
        is_pinia_store_factory: false,
        is_vue_reactive_object: false,
        bound_positional_params: None,
        callable_member_bounds: Vec::new(),
        is_string_literal_const: false,
    });
}

fn rust_has_pub(node: Node) -> bool {
    node.children(&mut node.walk())
        .any(|c| c.kind() == "visibility_modifier")
}

/// Name child is `identifier` for functions/consts/statics/mods,
/// `type_identifier` for types/structs/enums/traits.
fn rust_item_name(node: Node, source: &[u8]) -> Option<String> {
    let name_node = node
        .named_children(&mut node.walk())
        .find(|c| matches!(c.kind(), "identifier" | "type_identifier"))?;
    Some(text_of(name_node, source))
}

/// Handle `use` declarations. `pub use foo::Bar` emits a ReExport export (the
/// brought-in name is re-exposed by this module); all `use …` emit one or
/// more imports, one per leaf symbol.
fn extract_rust_use(
    node: Node,
    source: &[u8],
    exports: &mut Vec<ExportedSymbol>,
    imports: &mut Vec<ImportedSymbol>,
) {
    let is_pub = rust_has_pub(node);
    let line = node.start_position().row + 1;

    // The body is the first named child that isn't the visibility modifier:
    // a scoped_identifier, scoped_use_list, use_wildcard, or use_as_clause.
    let body = node
        .named_children(&mut node.walk())
        .find(|c| c.kind() != "visibility_modifier");
    let Some(body) = body else { return };

    let mut leaves: Vec<RustUseLeaf> = Vec::new();
    collect_rust_use_leaves(body, source, &[], &mut leaves);

    for leaf in leaves {
        // Rebuild the specifier as `segment::segment::name`.
        let specifier = if leaf.prefix.is_empty() {
            leaf.imported.clone()
        } else {
            format!("{}::{}", leaf.prefix.join("::"), leaf.imported)
        };

        let kind = if leaf.imported == "*" {
            ImportKind::Namespace
        } else {
            ImportKind::Named
        };

        imports.push(ImportedSymbol {
            local_name: leaf.local.clone(),
            imported_name: leaf.imported.clone(),
            kind,
            specifier: specifier.clone(),
            source_path: None,
            line,
            is_type_only: false,
            is_runtime_value: true,
            is_dynamic: false,
        });

        if is_pub && leaf.imported != "*" {
            exports.push(ExportedSymbol {
                name: leaf.local.clone(),
                kind: ExportKind::ReExport,
                line,
                reexport_source: Some(specifier),
                params: Vec::new(),
                is_type_only: false,
                local_name: None,
                is_primitive_literal: false,
                is_vue_ref_factory: false,
                is_pinia_store_factory: false,
                is_vue_reactive_object: false,
                bound_positional_params: None,
                callable_member_bounds: Vec::new(),
                is_string_literal_const: false,
            });
        }
    }
}

#[derive(Debug, Clone)]
struct RustUseLeaf {
    /// Path segments up to (but not including) the leaf.
    prefix: Vec<String>,
    /// Original name at the source (the leaf identifier, or `*`).
    imported: String,
    /// Local binding name — equal to `imported` unless renamed via `as`.
    local: String,
}

fn collect_rust_use_leaves(
    node: Node,
    source: &[u8],
    prefix: &[String],
    out: &mut Vec<RustUseLeaf>,
) {
    match node.kind() {
        "scoped_identifier" => {
            let segments = rust_scoped_segments(node, source);
            if segments.is_empty() {
                return;
            }
            let mut full = prefix.to_vec();
            full.extend(segments.iter().take(segments.len() - 1).cloned());
            let leaf = segments.last().cloned().unwrap_or_default();
            out.push(RustUseLeaf {
                prefix: full,
                imported: leaf.clone(),
                local: leaf,
            });
        }
        "identifier" | "type_identifier" => {
            let name = text_of(node, source);
            out.push(RustUseLeaf {
                prefix: prefix.to_vec(),
                imported: name.clone(),
                local: name,
            });
        }
        "scoped_use_list" => {
            // `a::b::{ X, Y }` — collect `a::b` as prefix, recurse into use_list.
            let mut inner_prefix = prefix.to_vec();
            if let Some(p) = node.named_children(&mut node.walk()).find(|c| {
                matches!(
                    c.kind(),
                    "scoped_identifier" | "identifier" | "self" | "crate" | "super"
                )
            }) {
                if p.kind() == "scoped_identifier" {
                    inner_prefix.extend(rust_scoped_segments(p, source));
                } else {
                    inner_prefix.push(text_of(p, source));
                }
            }
            if let Some(list) = node
                .named_children(&mut node.walk())
                .find(|c| c.kind() == "use_list")
            {
                for child in list.named_children(&mut list.walk()) {
                    collect_rust_use_leaves(child, source, &inner_prefix, out);
                }
            }
        }
        "use_list" => {
            for child in node.named_children(&mut node.walk()) {
                collect_rust_use_leaves(child, source, prefix, out);
            }
        }
        "use_wildcard" => {
            // `a::b::*` — subtree is a path followed by a `*` token.
            let mut inner_prefix = prefix.to_vec();
            if let Some(path) = node.named_children(&mut node.walk()).find(|c| {
                matches!(
                    c.kind(),
                    "scoped_identifier" | "identifier" | "self" | "crate" | "super"
                )
            }) {
                if path.kind() == "scoped_identifier" {
                    inner_prefix.extend(rust_scoped_segments(path, source));
                } else {
                    inner_prefix.push(text_of(path, source));
                }
            }
            out.push(RustUseLeaf {
                prefix: inner_prefix,
                imported: "*".into(),
                local: "*".into(),
            });
        }
        "use_as_clause" => {
            // `path as Alias` — first named child is the path, a later named
            // identifier is the alias.
            let path = node.named_children(&mut node.walk()).next();
            let alias = node
                .named_children(&mut node.walk())
                .skip(1)
                .find(|c| matches!(c.kind(), "identifier" | "type_identifier"));
            if let (Some(path), Some(alias)) = (path, alias) {
                let alias_name = text_of(alias, source);
                let mut tmp = Vec::new();
                collect_rust_use_leaves(path, source, prefix, &mut tmp);
                if let Some(mut leaf) = tmp.pop() {
                    leaf.local = alias_name;
                    out.push(leaf);
                }
            }
        }
        _ => {}
    }
}

/// Flatten a `scoped_identifier` AST node into its segment strings in
/// left-to-right order. `self` / `crate` / `super` are kept verbatim as
/// leading segments.
fn rust_scoped_segments(node: Node, source: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    rust_scoped_segments_into(node, source, &mut out);
    out
}

fn rust_scoped_segments_into(node: Node, source: &[u8], out: &mut Vec<String>) {
    match node.kind() {
        "scoped_identifier" => {
            for child in node.named_children(&mut node.walk()) {
                rust_scoped_segments_into(child, source, out);
            }
        }
        "identifier" | "type_identifier" | "self" | "crate" | "super" => {
            out.push(text_of(node, source));
        }
        _ => {}
    }
}

// -------------------------- Rust module graph --------------------------

/// Minimal module graph for resolving Rust `use` paths to files.
///
/// We don't implement a full name resolver — just enough to answer "given the
/// importing file and the path segments after `crate::` / `super::` / `self::`,
/// which file in the input set (if any) defines the last segment?".
#[derive(Debug, Default)]
struct RustModuleGraph {
    /// For each indexed `.rs` file, the crate root it belongs to (the nearest
    /// `lib.rs` / `main.rs` ancestor).
    crate_root: FxHashMap<PathBuf, PathBuf>,
    /// `(file, child_mod_name)` → resolved child file. Built from `pub mod foo;`
    /// declarations found during extraction.
    children: FxHashMap<(PathBuf, String), PathBuf>,
    /// Names of `mod foo;` declarations that matched no indexed file.
    unresolved_mod_names: FxHashSet<String>,
    /// Directories a file with [`FileExtract::declares_opaque_mods`] loads
    /// modules from.
    opaque_mod_dirs: FxHashSet<PathBuf>,
}

impl RustModuleGraph {
    fn build(per_file: &[(PathBuf, FileExtract)], known_paths: &FxHashSet<PathBuf>) -> Self {
        let rust_files: Vec<&PathBuf> = per_file
            .iter()
            .filter(|(p, _)| matches!(p.extension().and_then(|e| e.to_str()), Some("rs")))
            .map(|(p, _)| p)
            .collect();

        // `declared_mods[parent_file]` lists every file-backed submodule the
        // file declares via `mod foo;` — both `pub mod` and private `mod`. The
        // private ones matter for reachability (a private `mod foo;` still pulls
        // `foo.rs` into the crate) and let `use crate::foo::…` resolve through
        // crate-internal modules regardless of their visibility.
        let mut declared_mods: FxHashMap<PathBuf, Vec<ModDecl>> = FxHashMap::default();
        for (path, extract) in per_file {
            if !matches!(path.extension().and_then(|e| e.to_str()), Some("rs")) {
                continue;
            }
            if !extract.mod_decls.is_empty() {
                declared_mods.insert(path.clone(), extract.mod_decls.clone());
            }
        }

        // Identify crate roots: lib.rs / main.rs files.
        let crate_roots: Vec<&PathBuf> = rust_files
            .iter()
            .copied()
            .filter(|p| {
                matches!(
                    p.file_name().and_then(|n| n.to_str()),
                    Some("lib.rs") | Some("main.rs")
                )
            })
            .collect();

        // For each rust file, find its owning crate root: the deepest crate
        // root whose directory is an ancestor of the file.
        let mut crate_root = FxHashMap::default();
        for f in &rust_files {
            let mut best: Option<&PathBuf> = None;
            for root in &crate_roots {
                let Some(root_dir) = root.parent() else {
                    continue;
                };
                if f.starts_with(root_dir)
                    && best.is_none_or(|b: &PathBuf| {
                        b.parent().is_some_and(|bd| root_dir.starts_with(bd))
                    })
                {
                    best = Some(root);
                }
            }
            if let Some(root) = best {
                crate_root.insert((*f).clone(), root.clone());
            }
        }

        // Build children: for each file declaring `mod foo;`, probe its
        // `#[path]`, else `foo.rs` / `foo/mod.rs` in its child search directory.
        let mut children = FxHashMap::default();
        let mut unresolved_mod_names = FxHashSet::default();
        for (parent_file, mods) in &declared_mods {
            let Some(parent_dir) = parent_file.parent() else {
                continue;
            };
            let dir = rust_child_search_dir(parent_file);
            for m in mods {
                let candidates = match &m.path {
                    Some(path) => vec![parent_dir.join(path)],
                    None => vec![
                        dir.join(format!("{}.rs", m.name)),
                        dir.join(&m.name).join("mod.rs"),
                    ],
                };
                // `parent_file` is canonical, so a plain candidate is usually a
                // known path as spelled: its canonical form is itself.
                let resolved = candidates.into_iter().find_map(|candidate| {
                    if known_paths.contains(&candidate) {
                        return Some(candidate);
                    }
                    std::fs::canonicalize(candidate)
                        .ok()
                        .filter(|c| known_paths.contains(c))
                });
                match resolved {
                    Some(c) => {
                        children.insert((parent_file.clone(), m.name.clone()), c);
                    }
                    None => {
                        unresolved_mod_names.insert(m.name.clone());
                    }
                }
            }
        }

        let opaque_mod_dirs = per_file
            .iter()
            .filter(|(_, extract)| extract.declares_opaque_mods)
            .map(|(path, _)| rust_child_search_dir(path))
            .collect();

        Self {
            crate_root,
            children,
            unresolved_mod_names,
            opaque_mod_dirs,
        }
    }

    /// Module-inclusion edges: declaring file → the files it pulls in via
    /// `mod foo;`. Reachability follows these so a crate root reaches every
    /// `mod.rs` / submodule file in its module tree, even when no `use` ever
    /// references them (the `mod foo;` declaration alone makes `foo` part of the
    /// crate's compilation).
    fn mod_edges(&self) -> FxHashMap<PathBuf, Vec<PathBuf>> {
        let mut edges: FxHashMap<PathBuf, Vec<PathBuf>> = FxHashMap::default();
        for ((parent, _name), child) in &self.children {
            let bucket = edges.entry(parent.clone()).or_default();
            if !bucket.contains(child) {
                bucket.push(child.clone());
            }
        }
        edges
    }

    /// Resolve a Rust `use` specifier (e.g. `crate::a::b::Sym`, `super::X`,
    /// `self::y::Z`, `std::io::Read`) to the file that defines the last
    /// segment. Returns `None` for external crates or any segment that can't
    /// be found in the module graph.
    fn resolve(&self, importer: &Path, specifier: &str) -> Option<PathBuf> {
        let mut segs: Vec<&str> = specifier.split("::").collect();
        if segs.len() < 2 {
            return None;
        }

        let importer_buf = importer.to_path_buf();
        let mut current = match segs[0] {
            "crate" => {
                segs.remove(0);
                self.crate_root.get(&importer_buf)?.clone()
            }
            "self" => {
                segs.remove(0);
                importer_buf.clone()
            }
            "super" => {
                let mut cursor = self.parent_module(&importer_buf)?;
                segs.remove(0);
                while segs.first() == Some(&"super") {
                    cursor = self.parent_module(&cursor)?;
                    segs.remove(0);
                }
                cursor
            }
            _ => return None, // external crate (`serde`, `std`, …)
        };

        // All segments except the last are module steps; the last is the
        // exported symbol name in the resolved file.
        if segs.is_empty() {
            return None;
        }
        let _symbol = segs.pop()?;
        for seg in segs {
            if seg == "*" {
                return None;
            }
            match self.children.get(&(current.clone(), seg.to_string())) {
                Some(next) => current = next.clone(),
                None => return None,
            }
        }
        Some(current)
    }

    /// Return the module file one level above `file`. `mod.rs` / crate roots
    /// step up to their containing directory's module (the parent dir's
    /// `mod.rs`, sibling `<dir>.rs` Rust 2018 file, or crate root).
    fn parent_module(&self, file: &Path) -> Option<PathBuf> {
        // Crate roots have no parent module.
        if matches!(
            file.file_name().and_then(|n| n.to_str()),
            Some("lib.rs") | Some("main.rs")
        ) {
            return None;
        }
        let parent_dir = file.parent()?;

        // `mod.rs` → the declaring file lives one directory higher.
        // `x.rs` → the declaring file lives in the same directory (and the
        // module `x` itself lives inside `x/` if any; that `x/` is not the
        // declaring dir).
        let (declaring_dir, sibling_name) =
            if file.file_name().and_then(|n| n.to_str()) == Some("mod.rs") {
                (
                    parent_dir.parent()?,
                    parent_dir.file_name().and_then(|n| n.to_str()),
                )
            } else {
                (parent_dir, None)
            };

        // Rust 2018: `foo/mod.rs` can also be declared by a sibling `foo.rs`
        // at the grandparent level. Check that first, then the legacy `mod.rs`
        // and crate-root candidates.
        if let Some(name) = sibling_name {
            let candidate = declaring_dir.join(format!("{name}.rs"));
            if let Ok(c) = std::fs::canonicalize(&candidate) {
                return Some(c);
            }
        }
        for name in ["mod.rs", "lib.rs", "main.rs"] {
            let candidate = declaring_dir.join(name);
            if let Ok(c) = std::fs::canonicalize(&candidate) {
                return Some(c);
            }
        }

        // For a file like `a/b.rs`, the declaring module is either
        // `a/mod.rs` (already tried above) or the sibling `a.rs` next to `a/`.
        if let Some(dir_name) = parent_dir.file_name().and_then(|n| n.to_str())
            && let Some(grandparent) = parent_dir.parent()
        {
            let candidate = grandparent.join(format!("{dir_name}.rs"));
            if let Ok(c) = std::fs::canonicalize(&candidate) {
                return Some(c);
            }
        }
        None
    }
}

/// The directory a file's `mod foo;` resolves in: its own directory for a
/// crate root or a `mod.rs`, `<dir>/<stem>/` for any other module file.
fn rust_child_search_dir(parent_file: &Path) -> PathBuf {
    let parent_dir = parent_file.parent().unwrap_or(Path::new(""));
    let is_mod_rs = parent_file.file_name().is_some_and(|n| n == "mod.rs");
    if is_mod_rs || is_conventional_rust_crate_root(parent_file) {
        return parent_dir.to_path_buf();
    }
    let stem = parent_file.file_stem().unwrap_or_default();
    parent_dir.join(stem)
}

/// True for a file Cargo compiles as a crate root by convention: any `lib.rs`
/// / `main.rs`, `build.rs`, and a direct child of a member's `src/bin/`,
/// `tests/`, `benches/` or `examples/`. A `[[bin]] path` elsewhere is not seen
/// here: its `mod` declarations stay unresolved rather than misresolved.
pub(crate) fn is_conventional_rust_crate_root(path: &Path) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    let has_manifest = |d: &Path| d.join("Cargo.toml").is_file();
    match path.file_name().and_then(|n| n.to_str()) {
        Some("lib.rs" | "main.rs") => return true,
        Some("build.rs") => return has_manifest(dir),
        _ => {}
    }
    match dir.file_name().and_then(|n| n.to_str()) {
        Some("tests" | "benches" | "examples") => dir.parent().is_some_and(has_manifest),
        Some("bin") => dir
            .parent()
            .filter(|src| src.file_name().is_some_and(|n| n == "src"))
            .and_then(Path::parent)
            .is_some_and(has_manifest),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn extract_fixture(dir: &TempDir, name: &str, source: &str) -> FileExtract {
        let path = dir.path().join(name);
        fs::write(&path, source).unwrap();
        let file = SourceFile {
            language: Language::from_path(&path).unwrap(),
            path,
        };
        let mut parser = tree_sitter::Parser::new();
        let mut shared = SharedParse::new(&mut parser, file.language, source);
        extract_for(&file, &mut shared).unwrap()
    }

    #[test]
    fn file_extract_survives_a_cache_round_trip() {
        let dir = TempDir::new().unwrap();
        let rust = extract_fixture(
            &dir,
            "lib.rs",
            "mod a;\n#[path = \"x.rs\"]\nmod b;\npub use a::f;\n#[non_exhaustive]\npub enum E { A }\n",
        );
        let ts = extract_fixture(
            &dir,
            "page.ts",
            "'use client';\nimport { a } from './a';\nexport function f() { return a(1); }\n\
             const pages = import.meta.glob('./pages/*.ts', { eager: true });\n\
             const locale = (l: string) => import(`./locales/${l}`);\n\
             declare module 'vue' { interface X { y: number } }\n\
             class Tree { appendChild() {} }\n",
        );
        let vue = extract_fixture(
            &dir,
            "App.vue",
            "<script setup lang=\"ts\">\nimport { a } from './a';\na(1);\n</script>\n",
        );
        let markdown = extract_fixture(&dir, "guide.md", "<code src=\"./a.ts\"></code>\n");
        let html = extract_fixture(
            &dir,
            "index.html",
            "<script type=\"module\" src=\"./main.ts\"></script>\n",
        );
        assert!(!rust.mod_decls.is_empty() && !rust.rust_enums.is_empty());
        assert!(ts.has_use_client && !ts.calls.is_empty() && !ts.dynamic_dirs.is_empty());
        assert!(!ts.glob_imports.is_empty() && !ts.module_augmentations.is_empty());
        assert_ne!(ts.dom_tree_methods, DomTreeMethods::default());
        assert!(!vue.imports.is_empty() && !markdown.imports.is_empty());
        assert!(!html.imports.is_empty());

        for extract in [rust, ts, vue, markdown, html] {
            let bytes = bincode::serialize(&extract).unwrap();
            assert_eq!(
                bincode::deserialize::<FileExtract>(&bytes).unwrap(),
                extract
            );
        }
    }

    #[test]
    fn rust_mod_probing_takes_the_first_known_candidate() {
        let dir = TempDir::new().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        for rel in [
            "src/lib.rs",
            "src/foo.rs",
            "src/bar/mod.rs",
            "src/y.rs",
            "src/qux.rs",
            "src/qux/mod.rs",
            "other/baz_real.rs",
        ] {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "").unwrap();
        }
        fs::create_dir(root.join("src/x")).unwrap();
        std::os::unix::fs::symlink(root.join("other/baz_real.rs"), root.join("src/baz.rs"))
            .unwrap();
        let lib = root.join("src/lib.rs");
        let mod_decl = |name: &str, path: Option<&str>| ModDecl {
            name: name.to_owned(),
            path: path.map(str::to_owned),
        };
        let per_file = vec![(
            lib.clone(),
            FileExtract {
                mod_decls: vec![
                    mod_decl("foo", None),
                    mod_decl("bar", None),
                    mod_decl("q", Some("x/../y.rs")),
                    mod_decl("baz", None),
                    mod_decl("qux", None),
                ],
                ..FileExtract::default()
            },
        )];
        // `src/qux.rs` exists but is not indexed: `qux/mod.rs` is next in line.
        let known: FxHashSet<PathBuf> = [
            "src/lib.rs",
            "src/foo.rs",
            "src/bar/mod.rs",
            "src/y.rs",
            "src/qux/mod.rs",
            "other/baz_real.rs",
        ]
        .iter()
        .map(|rel| root.join(rel))
        .collect();

        let graph = RustModuleGraph::build(&per_file, &known);

        let child = |name: &str| graph.children.get(&(lib.clone(), name.to_owned())).cloned();
        assert_eq!(child("foo"), Some(root.join("src/foo.rs")));
        assert_eq!(child("bar"), Some(root.join("src/bar/mod.rs")));
        assert_eq!(child("q"), Some(root.join("src/y.rs")));
        assert_eq!(child("baz"), Some(root.join("other/baz_real.rs")));
        assert_eq!(child("qux"), Some(root.join("src/qux/mod.rs")));
        assert!(graph.unresolved_mod_names.is_empty());
    }

    #[test]
    fn resolver_discovery_keeps_the_first_walked_same_name_package() {
        let dir = TempDir::new().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
        };
        write("a/package.json", r#"{"name":"dup"}"#);
        write("a/tsconfig.json", "{}");
        write("a/vite.config.ts", "");
        write("a/src/x.ts", "");
        write(
            "b/package.json",
            r##"{"name":"dup","imports":{"#lib/*":"./lib/*"}}"##,
        );
        write("b/nuxt.config.ts", "");
        write("b/src/y.ts", "");
        let known: FxHashSet<PathBuf> = ["a/src/x.ts", "b/src/y.ts"]
            .iter()
            .map(|rel| root.join(rel))
            .collect();
        let first_walked = known.iter().next().unwrap().ancestors().nth(2).unwrap();

        let resolver = OxcPathResolver::discover(&known);

        assert_eq!(
            resolver.workspace_packages,
            [("dup".to_owned(), first_walked.to_path_buf())]
        );
        let mut resolver_dirs: Vec<&Path> =
            resolver.resolvers.iter().map(|r| r.dir.as_path()).collect();
        resolver_dirs.sort();
        assert_eq!(resolver_dirs, [root.join("a"), root.join("b")]);
        let alias_keys = |dir: &str| -> Vec<String> {
            let dir = root.join(dir);
            let resolver = resolver.resolvers.iter().find(|r| r.dir == dir).unwrap();
            resolver
                .aliases
                .iter()
                .map(|(key, _)| key.clone())
                .collect()
        };
        assert!(
            alias_keys("a").iter().any(|key| key.starts_with('@')),
            "vite `@`"
        );
        assert!(
            alias_keys("b").iter().any(|key| key.starts_with('~')),
            "nuxt `~`"
        );
        assert!(
            alias_keys("b").iter().any(|key| key.starts_with('#')),
            "subpath imports"
        );
    }

    #[test]
    fn jsdoc_import_specifiers_extracts_all_forms() {
        let body = r#"
         @import { Raw } from 'mdast-util-to-hast'
         @import Default from "default-pkg"
         @import * as NS from 'ns-pkg'
        "#;
        assert_eq!(
            jsdoc_import_specifiers(body),
            vec![
                "mdast-util-to-hast".to_string(),
                "default-pkg".to_string(),
                "ns-pkg".to_string(),
            ],
        );
    }

    #[test]
    fn jsdoc_import_without_from_clause_is_ignored() {
        // A malformed `@import` (no `from`) must not steal the next tag's `from`.
        let body = " @import { Broken }\n @import { Ok } from 'ok-pkg' ";
        assert_eq!(jsdoc_import_specifiers(body), vec!["ok-pkg".to_string()]);
    }

    #[test]
    fn jsdoc_import_binding_name_containing_from_does_not_break_extraction() {
        // A binding whose name contains the substring `from` (`fromPairs`,
        // `FromSchema`) must not be mistaken for the `from` keyword.
        let body = " @import { fromPairs, FromSchema } from 'lodash-es' ";
        assert_eq!(jsdoc_import_specifiers(body), vec!["lodash-es".to_string()]);
    }

    #[test]
    fn jsdoc_import_records_bare_specifier_as_type_only() {
        // Regression for #4854: a package referenced only via a JSDoc `@import`
        // tag in a `.js` file is a real (type-only) dependency, so its bare
        // specifier must appear in the index.
        let src = "/**\n * @import { Raw } from 'mdast-util-to-hast'\n */\nexport const x = 1;\n";
        let (_dir, index, _paths) = build_index(&[("raw.js", src)]);
        let bare = index.bare_specifiers();
        let info = bare
            .get("mdast-util-to-hast")
            .expect("JSDoc @import specifier must be indexed");
        assert!(
            info.type_only,
            "a JSDoc @import is a type-only reference, got: {info:?}"
        );
    }

    /// Build a tiny multi-file project under a tempdir and index it.
    fn build_index(files: &[(&str, &str)]) -> (TempDir, ImportIndex, Vec<PathBuf>) {
        let dir = TempDir::new().unwrap();
        let mut source_files = Vec::new();
        let mut paths = Vec::new();
        for (rel, content) in files {
            let p = dir.path().join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&p, content).unwrap();
            let lang = Language::from_path(&p).unwrap();
            source_files.push(SourceFile {
                path: p.clone(),
                language: lang,
            });
            paths.push(fs::canonicalize(&p).unwrap());
        }
        let refs: Vec<&SourceFile> = source_files.iter().collect();
        let index = ImportIndex::build(&refs);
        (dir, index, paths)
    }

    // Regression for #7858: only a local `<script src>` (document-relative `./` /
    // `../` or bundler-root-absolute `/`) is a project module; external URLs,
    // protocol-relative refs, `data:` URIs, and bare npm specifiers are not.
    #[test]
    fn local_script_specifier_accepts_local_rejects_external_issue_7858() {
        assert_eq!(
            local_script_specifier("./initialize.tsx"),
            Some("./initialize.tsx".to_string())
        );
        assert_eq!(
            local_script_specifier("../shared/a.ts"),
            Some("../shared/a.ts".to_string())
        );
        // Vite's bundler-root-absolute form resolves relative to the document dir.
        assert_eq!(
            local_script_specifier("/src/main.tsx"),
            Some("./src/main.tsx".to_string())
        );
        for external in [
            "https://cdn.example.com/x.js",
            "http://cdn.example.com/x.js",
            "//cdn.example.com/x.js",
            "data:text/javascript,console.log(1)",
            "react",
            "@scope/pkg",
            "",
        ] {
            assert_eq!(
                local_script_specifier(external),
                None,
                "`{external}` is not a local project module"
            );
        }
    }

    // Regression for #7858: `html_script_specifiers` picks the local `src` out of
    // each `<script>` tag regardless of attribute order / `type="module"`, and
    // drops external and bare targets. `<scripting>` is not a `<script>` tag.
    #[test]
    fn html_script_specifiers_extracts_local_only_issue_7858() {
        let html = "<!doctype html>\n<html><head>\n\
             <script src=\"https://cdn.example.com/react.js\"></script>\n\
             <script src=\"react\"></script>\n\
             <script type=\"module\" src=\"./initialize.tsx\"></script>\n\
             <script src=\"/src/main.tsx\" defer></script>\n\
             <scripting src=\"./not-a-script.ts\"></scripting>\n\
             </head></html>\n";
        assert_eq!(
            html_script_specifiers(html),
            vec!["./initialize.tsx".to_string(), "./src/main.tsx".to_string()],
        );
    }

    // Regression for #7858: an HTML `<script src="./x">` edge resolves to the
    // indexed module and makes it reachable when the HTML file is a BFS root —
    // the mechanism `unused-file` relies on to keep a Parcel/Vite app graph alive.
    #[test]
    fn html_script_src_resolves_and_reaches_indexed_module_issue_7858() {
        let (_dir, index, paths) = build_index(&[
            (
                "app/index.html",
                "<script type=\"module\" src=\"./initialize.tsx\"></script>\n",
            ),
            (
                "app/initialize.tsx",
                "import { Router } from './Router';\nexport const boot = Router;\n",
            ),
            ("app/Router.tsx", "export const Router = 1;\n"),
        ]);
        let html = &paths[0];
        let initialize = &paths[1];
        let router = &paths[2];

        let edge = index
            .get_imports(html)
            .iter()
            .find(|i| i.specifier == "./initialize.tsx")
            .expect("the HTML `<script src>` must be indexed as an import edge");
        assert_eq!(
            edge.source_path.as_ref(),
            Some(initialize),
            "the `<script src>` must resolve to the indexed entry module"
        );

        // Seeding the HTML file as a BFS root reaches the entry module and, transitively, its imports.
        let reachable = index.reachable_from(&[html.as_path()]);
        assert!(
            reachable.contains(initialize),
            "entry module must be reachable from the HTML entry"
        );
        assert!(
            reachable.contains(router),
            "modules imported by the entry must be reachable too"
        );
    }

    // Regression for #7436: a dynamic `import()` is a deferred, code-split load
    // that cannot form a module-initialization cycle, so its edge is excluded
    // from cycle detection. The only forward edge into `home` is the dynamic
    // `() => import('./home')` in `imports.ts` (elegant-router's generated hub),
    // so no cycle is reported even though `home` statically imports back to
    // `routes`, which statically reaches `imports`.
    #[test]
    fn dynamic_import_edge_does_not_form_cycle() {
        let (_dir, index, paths) = build_index(&[
            (
                "imports.ts",
                "export const views = { home: () => import('./home') };\n",
            ),
            (
                "routes.ts",
                "import { views } from './imports';\nexport const routes = views;\n",
            ),
            (
                "home.ts",
                "import { routes } from './routes';\nexport const home = routes;\n",
            ),
        ]);
        let imports_ts = &paths[0];
        let home_ts = &paths[2];

        // The dynamic-import edge is still in the graph for other consumers…
        let dyn_edge = index
            .get_imports(imports_ts)
            .iter()
            .find(|i| i.specifier == "./home")
            .expect("dynamic import edge must be indexed");
        assert!(
            dyn_edge.is_dynamic,
            "the `import()` edge must be tagged dynamic"
        );
        assert_eq!(
            dyn_edge.source_path.as_ref(),
            Some(home_ts),
            "the dynamic import must still resolve to its target"
        );

        // …but it is not traversed during cycle detection, so no spurious SCC.
        assert!(
            index.cycles().is_empty(),
            "code-split dynamic-import edge must not close a cycle, got: {:?}",
            index.cycles()
        );
    }

    // A genuine static eager cycle (both edges are `import` declarations read at
    // module-evaluation time) is still reported — the dynamic-import exclusion
    // must not introduce a false negative.
    #[test]
    fn static_import_cycle_is_still_reported() {
        let (_dir, index, paths) = build_index(&[
            ("a.ts", "import { b } from './b';\nexport const a = b;\n"),
            ("b.ts", "import { a } from './a';\nexport const b = a;\n"),
        ]);
        let a_ts = &paths[0];
        let b_ts = &paths[1];
        let cycle = index
            .cycle_for(a_ts)
            .expect("a static import cycle must still be reported");
        assert!(
            cycle.contains(a_ts) && cycle.contains(b_ts),
            "the reported cycle must contain both statically-cyclic modules, got: {cycle:?}"
        );
    }

    // Regression for #7720 (`HalseySpicy/Geeker-Admin`): a router registers its
    // views through `import.meta.glob`, and each view imports back from the
    // router — the glob is the only edge closing the loop. Lazily globbed views
    // load through `() => import(…)` thunks, so nothing evaluates at the router's
    // module-evaluation time and no cycle is reported. The same graph with an
    // eager glob does evaluate the views with the router, so its cycle stands.
    // Either way the views stay namespace-imported: dead-export liveness reads
    // the glob edge regardless of eagerness.
    #[test]
    fn lazy_glob_edge_does_not_form_cycle() {
        for (glob_call, want_cycle) in [
            ("import.meta.glob('./views/*.ts')", false),
            ("import.meta.glob('./views/*.ts', { eager: true })", true),
        ] {
            let router_src = format!("export const modules = {glob_call};\n");
            let (_dir, index, paths) = build_index(&[
                ("router.ts", &router_src),
                (
                    "views/home.ts",
                    "import { modules } from '../router';\nexport const home = modules;\n",
                ),
            ]);
            let router = &paths[0];
            let home = &paths[1];

            assert!(
                index.is_namespace_imported(home),
                "`{glob_call}` must namespace-import the view it matches"
            );
            assert_eq!(
                index.cycle_for(router).is_some(),
                want_cycle,
                "`{glob_call}`: cycle_for(router) must be {want_cycle}, got: {:?}",
                index.cycle_for(router)
            );
            assert_eq!(
                index.cycle_for(home).is_some(),
                want_cycle,
                "`{glob_call}`: cycle_for(views/home) must be {want_cycle}, got: {:?}",
                index.cycle_for(home)
            );
        }
    }

    // Unit check on the Tarjan adjacency: an edge tagged `is_dynamic` is dropped
    // from the graph (like `import type`), so it cannot close an SCC, while a
    // fully static two-node cycle still forms one.
    #[test]
    fn compute_cycles_excludes_dynamic_edges() {
        fn edge(target: &Path, is_dynamic: bool) -> ImportedSymbol {
            ImportedSymbol {
                local_name: String::new(),
                imported_name: "*".into(),
                kind: ImportKind::Namespace,
                specifier: String::new(),
                source_path: Some(target.to_path_buf()),
                line: 1,
                is_type_only: false,
                is_runtime_value: true,
                is_dynamic,
            }
        }
        let a = PathBuf::from("/a.ts");
        let b = PathBuf::from("/b.ts");

        // a → b static, b → a dynamic: the deferred edge is dropped, no cycle.
        let mut deferred: FxHashMap<PathBuf, Vec<ImportedSymbol>> = FxHashMap::default();
        deferred.insert(a.clone(), vec![edge(&b, false)]);
        deferred.insert(b.clone(), vec![edge(&a, true)]);
        assert!(
            compute_cycles(&deferred).is_empty(),
            "a dynamic edge must not close an SCC"
        );

        // Both edges static: the cycle stands.
        let mut eager: FxHashMap<PathBuf, Vec<ImportedSymbol>> = FxHashMap::default();
        eager.insert(a.clone(), vec![edge(&b, false)]);
        eager.insert(b.clone(), vec![edge(&a, false)]);
        assert_eq!(
            compute_cycles(&eager).len(),
            1,
            "a fully static two-node cycle must still be detected"
        );
    }

    // Regression for #1850: a bare specifier that names a workspace sibling
    // package resolves to that package's on-disk source entry, not its published
    // `dist/` entry — so the importer's `source_path` points at the sibling's
    // `src/index.ts` and the cross-package edge is recorded.
    #[test]
    fn cross_package_name_import_resolves_to_sibling_source_index() {
        let dir = TempDir::new().unwrap();
        // The depended-upon package: published entry points at dist/, source
        // lives in src/index.ts.
        fs::create_dir_all(dir.path().join("packages/lib/src")).unwrap();
        fs::write(
            dir.path().join("packages/lib/package.json"),
            r#"{"name":"@scope/lib","main":"./dist/index.js"}"#,
        )
        .unwrap();
        let lib_index = dir.path().join("packages/lib/src/index.ts");
        fs::write(&lib_index, "export const value = 1;\n").unwrap();

        // The consumer imports it by name.
        fs::create_dir_all(dir.path().join("packages/app/src")).unwrap();
        fs::write(
            dir.path().join("packages/app/package.json"),
            r#"{"name":"@scope/app"}"#,
        )
        .unwrap();
        let app_index = dir.path().join("packages/app/src/index.ts");
        fs::write(
            &app_index,
            "import { value } from '@scope/lib';\nexport const used = value;\n",
        )
        .unwrap();

        let lib_src = SourceFile {
            path: lib_index.clone(),
            language: Language::TypeScript,
        };
        let app_src = SourceFile {
            path: app_index.clone(),
            language: Language::TypeScript,
        };
        let refs = vec![&lib_src, &app_src];
        let index = ImportIndex::build(&refs);

        let canon_app = fs::canonicalize(&app_index).unwrap();
        let canon_lib = fs::canonicalize(&lib_index).unwrap();
        let imp = index
            .get_imports(&canon_app)
            .iter()
            .find(|i| i.specifier == "@scope/lib")
            .expect("import of @scope/lib must be indexed");
        assert_eq!(
            imp.source_path.as_ref(),
            Some(&canon_lib),
            "cross-package name import must resolve to the sibling's source index"
        );
    }

    // Regression for #1556: a `.md` / `.mdx` doc page imports a component via a
    // relative ESM specifier; the import edge is collected and resolved to the
    // component's source file exactly like a `.ts` import, so the component
    // counts as cross-file used.
    #[test]
    fn markdown_and_mdx_imports_are_collected_and_resolved() {
        let (_dir, index, paths) = build_index(&[
            (
                "components/DetailedExplanation.jsx",
                "export const DetailedExplanation = () => null;\n",
            ),
            (
                "docs/CodeStructure.md",
                "# Heading\n\nimport { DetailedExplanation } from '../components/DetailedExplanation'\n\n<DetailedExplanation />\n",
            ),
            (
                "docs/side-effects.mdx",
                "import { DetailedExplanation } from '../components/DetailedExplanation'\n\n<DetailedExplanation />\n",
            ),
        ]);

        let component = &paths[0];
        let md = &paths[1];
        let mdx = &paths[2];

        for (label, doc) in [("md", md), ("mdx", mdx)] {
            let imp = index
                .get_imports(doc)
                .iter()
                .find(|i| i.local_name == "DetailedExplanation")
                .unwrap_or_else(|| panic!("{label} import must be indexed"));
            assert_eq!(
                imp.source_path.as_ref(),
                Some(component),
                "{label} import must resolve to the component source"
            );
        }

        // The named import flows into the per-symbol usage map, so dead-export
        // sees the component as used.
        assert_eq!(
            index.get_usages(component, "DetailedExplanation").len(),
            2,
            "both doc pages register a usage of the component"
        );
    }

    // Prose containing the word "import" and `import` lines inside fenced code
    // blocks are not real ESM imports — they must not produce edges.
    #[test]
    fn markdown_prose_and_code_fences_are_not_treated_as_imports() {
        let (_dir, index, paths) = build_index(&[
            ("lib/widget.ts", "export const Widget = 1;\n"),
            (
                "docs/guide.md",
                "You can import the widget when needed.\n\n```ts\nimport { Widget } from '../lib/widget'\n```\n",
            ),
        ]);

        let doc = &paths[1];
        assert!(
            index.get_imports(doc).is_empty(),
            "prose and fenced-code imports must not create edges"
        );
    }

    /// Index a project reached through a symlinked directory, mirroring macOS
    /// where `/tmp` is a symlink to `/private/tmp`. Both the indexed file keys
    /// and the resolved import targets are canonicalized, so a relative import
    /// to a real on-disk file resolves regardless of the symlinked spelling —
    /// and the per-file `canonical(raw)` lookup the rules use lands on the same
    /// key. A genuinely missing target still stays unresolved.
    #[cfg(unix)]
    #[test]
    fn symlinked_project_resolves_relative_imports_issue_2029() {
        let real = TempDir::new().unwrap();
        fs::create_dir_all(real.path().join("sub/deep")).unwrap();
        fs::write(real.path().join("errors.js"), "export const e = 1;").unwrap();
        fs::write(
            real.path().join("sub/deep/a.ts"),
            "import { e } from '../../errors.js';\nimport { z } from '../../missing.js';",
        )
        .unwrap();

        let link_parent = TempDir::new().unwrap();
        let link = link_parent.path().join("via_link");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();

        let importer = SourceFile {
            path: link.join("sub/deep/a.ts"),
            language: Language::Tsx,
        };
        let target = SourceFile {
            path: link.join("errors.js"),
            language: Language::JavaScript,
        };
        let refs = vec![&importer, &target];
        let index = ImportIndex::build(&refs);

        let canon_target = std::fs::canonicalize(&target.path).unwrap();

        // The rule canonicalizes the raw (symlinked) importer path first; that
        // lookup must hit the index and surface the imports.
        let imports = index.get_imports(&index.canonical(&importer.path));
        assert_eq!(imports.len(), 2);

        let resolved = imports.iter().find(|i| i.local_name == "e").unwrap();
        assert_eq!(
            resolved.source_path.as_ref(),
            Some(&canon_target),
            "existing import through a symlinked dir must resolve"
        );

        let missing = imports.iter().find(|i| i.local_name == "z").unwrap();
        assert!(
            missing.source_path.is_none(),
            "genuinely missing import must stay unresolved"
        );
    }

    // #7745: the index keys every file by its canonical absolute path, but a rule
    // looks a file up by the raw `ctx.path`, which is relative under
    // `comply <relative-dir>`. A path-keyed accessor must resolve the relative
    // spelling to the stored canonical key through the raw→canonical map, or the
    // whole cross-file feature (arity resolution, usages, importers) silently
    // returns empty under the common relative invocation.
    #[test]
    fn accessors_resolve_relative_lookup_to_canonical_key() {
        let relative = PathBuf::from("app/utils/consumer.ts");
        let canonical = PathBuf::from("/abs/app/utils/consumer.ts");

        let mut imports = FxHashMap::default();
        imports.insert(
            canonical.clone(),
            vec![ImportedSymbol {
                local_name: "getShortcutKey".to_string(),
                imported_name: "getShortcutKey".to_string(),
                kind: ImportKind::Named,
                specifier: "./shortcut".to_string(),
                source_path: Some(PathBuf::from("/abs/app/utils/shortcut.ts")),
                line: 1,
                is_type_only: false,
                is_runtime_value: true,
                is_dynamic: false,
            }],
        );
        let mut canonical_map = FxHashMap::default();
        canonical_map.insert(relative.clone(), canonical.clone());

        let index = ImportIndex {
            imports,
            canonical: canonical_map,
            ..Default::default()
        };

        // Raw relative spelling (the `ctx.path` a rule passes) resolves.
        assert_eq!(index.get_imports(&relative).len(), 1);
        // The canonical spelling itself still resolves — the fallback is identity.
        assert_eq!(index.get_imports(&canonical).len(), 1);
        // An unrelated, unindexed path stays empty.
        assert!(index.get_imports(Path::new("/abs/other.ts")).is_empty());
    }

    #[test]
    fn indexes_named_exports() {
        let (_dir, index, paths) = build_index(&[(
            "util.ts",
            "export const foo = 1; export function bar() {} export type Baz = number;",
        )]);
        let exports = index.get_exports(&paths[0]);
        let names: Vec<&str> = exports.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"foo"));
        assert!(names.contains(&"bar"));
        assert!(names.contains(&"Baz"));
    }

    // #7841: a bare-identifier default export (`export default i18n`, where
    // `i18n` is an existing named binding) records the referenced binding as the
    // default export's `local_name` — the bare-identifier analogue of
    // `export { i18n as default }`. A non-identifier default (a literal, a
    // function/class declaration, an object, a call) keeps `local_name: None`.
    #[test]
    fn bare_identifier_default_export_records_local_name() {
        let (_dir, index, paths) = build_index(&[(
            "locales.ts",
            "export const i18n = createI18n();\nexport default i18n;",
        )]);
        let default = index
            .get_exports(&paths[0])
            .iter()
            .find(|e| e.name == "default")
            .expect("default export must be indexed")
            .clone();
        assert_eq!(
            default.local_name.as_deref(),
            Some("i18n"),
            "`export default i18n` must record `i18n` as the default's local binding"
        );

        // Non-identifier defaults introduce a fresh default distinct from any
        // named binding, so they carry no local binding name.
        for src in [
            "export default 42;",
            "export default function foo() {}",
            "export default class Widget {}",
            "export default {};",
            "export default createI18n();",
        ] {
            let (_d, idx, p) = build_index(&[("m.ts", src)]);
            let default = idx
                .get_exports(&p[0])
                .iter()
                .find(|e| e.name == "default")
                .unwrap_or_else(|| panic!("default export must be indexed for `{src}`"))
                .clone();
            assert_eq!(
                default.local_name, None,
                "non-identifier default `{src}` must keep local_name None"
            );
        }
    }

    #[test]
    fn indexes_ambient_declare_exports_issue_2030() {
        // Regression for rbaumier/comply#2030 — ambient `export declare …`
        // declarations are body-less but importable named exports. `import-named`
        // reads this index, so every ambient form must be recorded or the import
        // is wrongly flagged "not exported".
        let (_dir, index, paths) = build_index(&[(
            "shared.ts",
            "export declare function test(name: string): void;\n\
             export declare const cfg: number;\n\
             export declare class Helper {}\n\
             export declare enum Mode { A, B }\n\
             export declare namespace NS { const x: number; }",
        )]);
        let exports = index.get_exports(&paths[0]);
        let names: Vec<&str> = exports.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"test"), "ambient function must be indexed");
        assert!(names.contains(&"cfg"), "ambient const must be indexed");
        assert!(names.contains(&"Helper"), "ambient class must be indexed");
        assert!(names.contains(&"Mode"), "ambient enum must be indexed");
        assert!(names.contains(&"NS"), "ambient namespace must be indexed");
    }

    #[test]
    fn ambient_function_import_links_usage_issue_2030() {
        // The end-to-end shape from the issue: importing `{ test }` from a module
        // that exports it via `export declare function` must link as a usage (so
        // `import-named` sees the export) — while a name the module does NOT
        // export stays unlinked (true positive preserved).
        let (_dir, index, paths) = build_index(&[
            (
                "shared.ts",
                "export declare function test(name: string): void;",
            ),
            (
                "app.ts",
                "import { test, missing } from './shared.js';\ntest('x');",
            ),
        ]);
        let shared = &paths[0];
        assert_eq!(
            index.get_usages(shared, "test").len(),
            1,
            "ambient-exported `test` import must link to the exporting file"
        );
        // The export set drives `import-named`: `test` is present (no FP),
        // `missing` is absent (true positive stays). The usage map links by
        // import statement and does not encode export presence, so the export
        // set is what the rule checks against.
        let names: Vec<&str> = index
            .get_exports(shared)
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert!(names.contains(&"test"));
        assert!(!names.contains(&"missing"));
    }

    #[test]
    fn overload_signature_yields_single_export() {
        // A body-less overload signature paired with an implementation is one
        // export, not two — the ambient-declaration handling must not regress
        // this dedup.
        let (_dir, index, paths) = build_index(&[(
            "m.ts",
            "export function f(a: string): void;\n\
             export function f(a: number): void;\n\
             export function f(a: any): void {}",
        )]);
        let count = index
            .get_exports(&paths[0])
            .iter()
            .filter(|e| e.name == "f")
            .count();
        assert_eq!(count, 1, "overloaded export must yield exactly one export");
    }

    #[test]
    fn indexes_destructured_object_export() {
        // Regression for rbaumier/comply#37 — names introduced by a
        // destructured `export const { ... } = obj` are real exports.
        let (_dir, index, paths) = build_index(&[(
            "client.ts",
            "declare const authClient: any; export const { signIn, signOut, resetPassword } = authClient;",
        )]);
        let exports = index.get_exports(&paths[0]);
        let names: Vec<&str> = exports.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"signIn"));
        assert!(names.contains(&"signOut"));
        assert!(names.contains(&"resetPassword"));
    }

    #[test]
    fn indexes_destructured_array_export() {
        let (_dir, index, paths) = build_index(&[(
            "m.ts",
            "declare const arr: any; export const [first, second] = arr;",
        )]);
        let exports = index.get_exports(&paths[0]);
        let names: Vec<&str> = exports.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"first"));
        assert!(names.contains(&"second"));
    }

    #[test]
    fn indexes_renamed_destructured_export() {
        let (_dir, index, paths) = build_index(&[(
            "m.ts",
            "declare const obj: any; export const { foo: bar } = obj;",
        )]);
        let exports = index.get_exports(&paths[0]);
        let names: Vec<&str> = exports.iter().map(|e| e.name.as_str()).collect();
        // `foo: bar` exports the local name `bar`, not `foo`.
        assert!(names.contains(&"bar"));
        assert!(!names.contains(&"foo"));
    }

    #[test]
    fn indexes_default_export() {
        let (_dir, index, paths) = build_index(&[("m.ts", "export default function hello() {}")]);
        let exports = index.get_exports(&paths[0]);
        assert_eq!(exports.len(), 1);
        assert_eq!(exports[0].name, "default");
        assert_eq!(exports[0].kind, ExportKind::Default);
    }

    #[test]
    fn indexes_named_import_and_links_usage() {
        let (_dir, index, paths) = build_index(&[
            ("util.ts", "export const foo = 1;"),
            ("app.ts", "import { foo } from './util';\nfoo + 1;"),
        ]);
        let util = &paths[0];
        let app = &paths[1];

        let imports = index.get_imports(app);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].local_name, "foo");
        assert_eq!(imports[0].source_path.as_ref(), Some(util));

        let usages = index.get_usages(util, "foo");
        assert_eq!(usages.len(), 1);
        assert_eq!(&usages[0].importer, app);
    }

    #[test]
    fn handles_renamed_imports() {
        let (_dir, index, paths) = build_index(&[
            ("m.ts", "export const original = 1;"),
            ("a.ts", "import { original as renamed } from './m';"),
        ]);
        let imports = index.get_imports(&paths[1]);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].imported_name, "original");
        assert_eq!(imports[0].local_name, "renamed");

        // Usage keyed by the exported name, not the local.
        assert_eq!(index.get_usages(&paths[0], "original").len(), 1);
        assert!(index.get_usages(&paths[0], "renamed").is_empty());
    }

    #[test]
    fn default_import_links_to_default_export() {
        let (_dir, index, paths) = build_index(&[
            ("m.ts", "export default class Thing {}"),
            ("a.ts", "import Thing from './m';"),
        ]);
        assert_eq!(index.get_usages(&paths[0], "default").len(), 1);
    }

    #[test]
    fn namespace_import_does_not_link_individual_usages() {
        let (_dir, index, paths) = build_index(&[
            ("m.ts", "export const a = 1; export const b = 2;"),
            ("u.ts", "import * as ns from './m';"),
        ]);
        // Namespace imports don't populate per-symbol usages — too lossy —
        // but they DO show up in get_imports + get_importers.
        assert!(index.get_usages(&paths[0], "a").is_empty());
        let importers = index.get_importers(&paths[0]);
        assert_eq!(importers.len(), 1);
        assert_eq!(importers[0], paths[1]);
    }

    #[test]
    fn side_effect_import_is_indexed() {
        let (_dir, index, paths) =
            build_index(&[("m.ts", "console.log('side');"), ("a.ts", "import './m';")]);
        let imports = index.get_imports(&paths[1]);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].kind, ImportKind::SideEffect);
    }

    #[test]
    fn resolves_index_files() {
        let (_dir, index, paths) = build_index(&[
            ("lib/index.ts", "export const x = 1;"),
            ("app.ts", "import { x } from './lib';"),
        ]);
        assert_eq!(index.get_usages(&paths[0], "x").len(), 1);
    }

    #[test]
    fn js_extension_specifier_resolves_to_ts_source() {
        // Regression for rbaumier/comply#968 — TypeScript ESM requires the
        // emitted `.js` extension in specifiers even when the source is `.ts`.
        let (_dir, index, paths) = build_index(&[
            ("core/checks.ts", "export const fmt = 1;"),
            ("locales/zh.ts", "import { fmt } from '../core/checks.js';"),
        ]);
        let imports = index.get_imports(&paths[1]);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source_path.as_ref(), Some(&paths[0]));
    }

    #[test]
    fn mjs_extension_specifier_resolves_to_mts_source() {
        let (_dir, index, paths) = build_index(&[
            ("util.mts", "export const u = 1;"),
            ("app.mts", "import { u } from './util.mjs';"),
        ]);
        let imports = index.get_imports(&paths[1]);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source_path.as_ref(), Some(&paths[0]));
    }

    #[test]
    fn exact_js_file_takes_priority_over_ts_counterpart() {
        let (_dir, index, paths) = build_index(&[
            ("foo.js", "export const f = 1;"),
            ("foo.ts", "export const f = 2;"),
            ("app.ts", "import { f } from './foo.js';"),
        ]);
        let imports = index.get_imports(&paths[2]);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source_path.as_ref(), Some(&paths[0]));
    }

    #[test]
    fn js_extension_specifier_without_any_source_stays_unresolved() {
        let (_dir, index, paths) = build_index(&[("app.ts", "import { x } from './missing.js';")]);
        let imports = index.get_imports(&paths[0]);
        assert_eq!(imports.len(), 1);
        assert!(imports[0].source_path.is_none());
    }

    #[test]
    fn bare_specifiers_stay_unresolved() {
        let (_dir, index, paths) = build_index(&[("a.ts", "import { useState } from 'react';")]);
        let imports = index.get_imports(&paths[0]);
        assert_eq!(imports.len(), 1);
        assert!(imports[0].source_path.is_none());
    }

    #[test]
    fn import_equals_require_records_bare_specifier() {
        // `import X = require("pkg")` is a real import of `pkg`; the in-scope
        // alias form `import Y = Foo` references an existing binding and is not
        // an import edge.
        let (_dir, index, paths) = build_index(&[(
            "a.ts",
            "import Deque = require(\"denque\");\nimport Y = Deque;\nexport const q = new Deque();",
        )]);
        let imports = index.get_imports(&paths[0]);
        assert_eq!(
            imports.len(),
            1,
            "only the require(...) form is an import edge: {imports:?}"
        );
        assert_eq!(imports[0].specifier, "denque");
        assert!(imports[0].source_path.is_none());
        assert!(index.bare_specifiers().contains_key("denque"));
    }

    #[test]
    fn rust_external_crates_not_in_bare_specifiers() {
        // Regression: unresolved Rust `use` paths (external crates) must not
        // appear in bare_specifiers() — they are not npm packages.
        let (_dir, index, _paths) = build_index(&[(
            "lib.rs",
            "use turbopack_ecmascript_plugins::transform::StyledComponents;\nuse patterns::*;\n",
        )]);
        let bare = index.bare_specifiers();
        assert!(
            !bare.contains_key("turbopack_ecmascript_plugins"),
            "Rust external crate should not be in bare_specifiers"
        );
        assert!(
            !bare.contains_key("patterns"),
            "Rust module path should not be in bare_specifiers"
        );
    }

    #[test]
    fn reexport_emits_reexport_symbols() {
        let (_dir, index, paths) = build_index(&[
            ("a.ts", "export const a = 1;"),
            ("barrel.ts", "export { a } from './a';"),
        ]);
        let exports = index.get_exports(&paths[1]);
        assert_eq!(exports.len(), 1);
        assert_eq!(exports[0].name, "a");
        assert_eq!(exports[0].kind, ExportKind::ReExport);
        assert_eq!(exports[0].reexport_source.as_deref(), Some("./a"));
    }

    #[test]
    fn star_reexport_emits_star_symbol() {
        let (_dir, index, paths) = build_index(&[
            ("a.ts", "export const a = 1;"),
            ("barrel.ts", "export * from './a';"),
        ]);
        let exports = index.get_exports(&paths[1]);
        assert_eq!(exports.len(), 1);
        assert_eq!(exports[0].kind, ExportKind::StarReExport);
    }

    #[test]
    fn reexport_without_import_propagates_usage_to_origin() {
        // Regression for #3277: `a.ts` exports `foo`; `b.js` re-exports it in
        // place — `export { foo } from './a'` with NO matching `import { foo }`
        // statement; `c.ts` consumes it through the barrel. The chain is real,
        // so `foo` on `a.ts` must register a usage even though `b.js` has no
        // import edge to drive the old import-matching propagation.
        let (_dir, index, paths) = build_index(&[
            ("a.ts", "export const foo = 1;"),
            ("b.js", "export { foo } from './a.ts';"),
            ("c.ts", "import { foo } from './b.js';\nfoo + 1;"),
        ]);
        let usages = index.get_usages(&paths[0], "foo");
        assert_eq!(
            usages.len(),
            1,
            "usage of `foo` on the consumer must flow back to its origin: {usages:?}"
        );
        assert_eq!(&usages[0].importer, &paths[2]);
    }

    #[test]
    fn aliased_reexport_without_import_propagates_to_original_name() {
        // `export { foo as bar } from './a'` (no import) consumed as `bar`
        // propagates to the ORIGINAL name `foo` in `./a`, not `bar`.
        let (_dir, index, paths) = build_index(&[
            ("a.ts", "export const foo = 1;"),
            ("b.js", "export { foo as bar } from './a.ts';"),
            ("c.ts", "import { bar } from './b.js';\nbar + 1;"),
        ]);
        assert_eq!(
            index.get_usages(&paths[0], "foo").len(),
            1,
            "usage must propagate to the original name `foo`"
        );
        assert!(
            index.get_usages(&paths[0], "bar").is_empty(),
            "the alias `bar` is not an export name on the origin"
        );
    }

    #[test]
    fn import_then_reexport_still_propagates_usage() {
        // The import-then-reexport form — `import { foo } from './a'` followed
        // by `export { foo } from './a'` — must keep propagating. The barrel
        // both imports `foo` directly (one usage of the origin) and re-exports
        // it; the consumer's usage flows through the re-export (a second usage).
        let (_dir, index, paths) = build_index(&[
            ("a.ts", "export const foo = 1;"),
            (
                "barrel.ts",
                "import { foo } from './a';\nexport { foo } from './a';",
            ),
            ("c.ts", "import { foo } from './barrel';\nfoo + 1;"),
        ]);
        let usages = index.get_usages(&paths[0], "foo");
        assert!(
            usages.iter().any(|u| u.importer == paths[1]),
            "barrel's own direct import is a usage of the origin: {usages:?}"
        );
        assert!(
            usages.iter().any(|u| u.importer == paths[2]),
            "consumer's usage must flow through the re-export to the origin: {usages:?}"
        );
    }

    #[test]
    fn genuinely_dead_export_stays_unused_through_reexport_machinery() {
        // Guardrail: a barrel that re-exports `used` (no import) does NOT make
        // the origin's sibling `orphan` look used. `orphan` is exported, never
        // imported, never re-exported — it must stay with zero usages.
        let (_dir, index, paths) = build_index(&[
            ("a.ts", "export const used = 1;\nexport const orphan = 2;"),
            ("b.js", "export { used } from './a.ts';"),
            ("c.ts", "import { used } from './b.js';\nused + 1;"),
        ]);
        assert_eq!(index.get_usages(&paths[0], "used").len(), 1);
        assert!(
            index.get_usages(&paths[0], "orphan").is_empty(),
            "an export reached by no import and no re-export must stay unused"
        );
    }

    #[test]
    fn tracks_usages_from_multiple_importers() {
        let (_dir, index, paths) = build_index(&[
            ("m.ts", "export const foo = 1;"),
            ("a.ts", "import { foo } from './m';"),
            ("b.ts", "import { foo } from './m';"),
        ]);
        let usages = index.get_usages(&paths[0], "foo");
        assert_eq!(usages.len(), 2);
    }

    #[test]
    fn is_exported_anywhere_checks_all_files() {
        let (_dir, index, _paths) = build_index(&[
            ("a.ts", "export const alpha = 1;"),
            ("b.ts", "export const beta = 2;"),
        ]);
        assert!(index.is_exported_anywhere("alpha"));
        assert!(index.is_exported_anywhere("beta"));
        assert!(!index.is_exported_anywhere("gamma"));
    }

    #[test]
    fn empty_input_yields_empty_index() {
        let index = ImportIndex::build(&[]);
        assert!(index.get_exports(Path::new("nothing.ts")).is_empty());
        assert!(index.get_imports(Path::new("nothing.ts")).is_empty());
    }

    #[test]
    fn call_sites_distinguish_new_vs_plain_calls() {
        let (_dir, index, paths) = build_index(&[
            ("util.ts", "export function Widget() {}"),
            (
                "app.ts",
                "import { Widget } from './util';\nconst a = new Widget();\nconst b = Widget();\n",
            ),
        ]);
        let sites = index.get_call_sites(&paths[0], "Widget");
        assert_eq!(sites.len(), 2);
        assert_eq!(sites.iter().filter(|s| s.kind == CallKind::New).count(), 1);
        assert_eq!(sites.iter().filter(|s| s.kind == CallKind::Call).count(), 1);
        assert!(sites.iter().all(|s| s.path == paths[1]));
    }

    #[test]
    fn call_sites_translate_renamed_imports() {
        let (_dir, index, paths) = build_index(&[
            ("util.ts", "export function Widget() {}"),
            (
                "app.ts",
                "import { Widget as W } from './util';\nconst a = new W();\nconst b = W();\n",
            ),
        ]);
        // Keyed by the *exported* name, not the local rename.
        let sites = index.get_call_sites(&paths[0], "Widget");
        assert_eq!(sites.len(), 2);
        assert!(index.get_call_sites(&paths[0], "W").is_empty());
    }

    #[test]
    fn call_sites_skip_member_access() {
        let (_dir, index, paths) = build_index(&[
            ("util.ts", "export function Widget() {}"),
            (
                "app.ts",
                "import * as ns from './util';\nconst a = ns.Widget();\n",
            ),
        ]);
        // Namespace member-access is out of scope — no call-site recorded.
        assert!(index.get_call_sites(&paths[0], "Widget").is_empty());
    }

    #[test]
    fn vue_sfc_imports_and_exports_indexed() {
        let dir = TempDir::new().unwrap();
        let vue_path = dir.path().join("App.vue");
        fs::write(
            &vue_path,
            "<script setup>\nimport { ref } from 'vue';\nconst x = ref(0);\n</script>\n<template><div/></template>",
        )
        .unwrap();
        let source_file = SourceFile {
            path: vue_path.clone(),
            language: Language::Vue,
        };
        let index = ImportIndex::build(&[&source_file]);
        let canon = std::fs::canonicalize(&vue_path).unwrap();
        let exports = index.get_exports(&canon);
        assert!(
            exports.iter().any(|e| e.name == "default"),
            "Vue SFC should have implicit default export, got: {exports:?}"
        );
        let imports = index.get_imports(&canon);
        assert!(
            imports.iter().any(|i| i.specifier == "vue"),
            "Vue SFC should index imports from <script setup>, got: {imports:?}"
        );
    }

    // Regression for #7457 — a `<script setup lang="tsx">` block embeds JSX the
    // plain TypeScript grammar can't parse; its imports must still be indexed
    // (the block is parsed with the JSX-aware TSX grammar). The `import` is
    // placed *after* a JSX render function so the non-JSX grammar's error
    // recovery drops it — the exact node the fix must preserve.
    #[test]
    fn vue_sfc_tsx_script_block_imports_indexed() {
        let dir = TempDir::new().unwrap();
        let vue_path = dir.path().join("TableColumn.vue");
        fs::write(
            &vue_path,
            "<script setup lang=\"tsx\">\nconst Render = (i: any) => <Item className=\"c\">{i}</Item>;\nimport { formatValue } from './utils';\nconst use = () => formatValue(1);\n</script>\n<template><div/></template>",
        )
        .unwrap();
        let source_file = SourceFile {
            path: vue_path.clone(),
            language: Language::Vue,
        };
        let index = ImportIndex::build(&[&source_file]);
        let canon = std::fs::canonicalize(&vue_path).unwrap();
        let imports = index.get_imports(&canon);
        assert!(
            imports.iter().any(|i| i.specifier == "./utils"),
            "lang=tsx <script setup> should index its imports, got: {imports:?}"
        );
    }

    #[test]
    fn vue_sfc_ts_file_can_import_vue() {
        let dir = TempDir::new().unwrap();
        let vue_path = dir.path().join("Comp.vue");
        fs::write(
            &vue_path,
            "<script setup>\nconst x = 1;\n</script>\n<template><div/></template>",
        )
        .unwrap();
        let ts_path = dir.path().join("main.ts");
        fs::write(&ts_path, "import Comp from './Comp.vue';").unwrap();
        let vue_file = SourceFile {
            path: vue_path.clone(),
            language: Language::Vue,
        };
        let ts_file = SourceFile {
            path: ts_path.clone(),
            language: Language::TypeScript,
        };
        let index = ImportIndex::build(&[&vue_file, &ts_file]);
        let canon_vue = std::fs::canonicalize(&vue_path).unwrap();
        let canon_ts = std::fs::canonicalize(&ts_path).unwrap();
        let imports = index.get_imports(&canon_ts);
        assert!(
            imports
                .iter()
                .any(|i| i.source_path.as_deref() == Some(canon_vue.as_path())),
            "TS file should resolve import of .vue file, got: {imports:?}"
        );
    }

    // Regression for #7893: an export consumed only by a `.vue` SFC
    // `<script setup>` block must register a usage so dead-export does not flag
    // it. The SFC script's `import { useChunkUpload } from '@/composables/...'`
    // is extracted and resolved through the Vite `@` alias exactly like a TS/JS
    // importer, so the consumed export is cross-file live.
    #[test]
    fn vue_sfc_script_import_registers_usage_issue_7893() {
        let (_dir, index, paths) = build_index(&[
            ("vite.config.js", "export default {};\n"),
            (
                "src/composables/useChunkUpload.js",
                "export function useChunkUpload(opts = {}) { return opts; }\n",
            ),
            (
                "src/view/media/chunkUpload.vue",
                "<script setup>\nimport { useChunkUpload } from '@/composables/useChunkUpload'\nconst { tasks } = useChunkUpload()\n</script>\n<template><div/></template>",
            ),
        ]);
        let composable_canon = &paths[1];
        assert!(
            !index
                .get_usages(composable_canon, "useChunkUpload")
                .is_empty(),
            "useChunkUpload is imported by a .vue SFC and must not be dead",
        );
    }

    // ----------------------------- Rust tests -----------------------------

    #[test]
    fn rust_indexes_pub_items() {
        let (_dir, index, paths) = build_index(&[(
            "lib.rs",
            "pub fn foo() {}\n\
             pub struct Bar;\n\
             pub enum Baz { A }\n\
             pub trait Quux {}\n\
             pub type Alias = i32;\n\
             pub const K: i32 = 1;\n\
             pub static S: i32 = 2;\n\
             fn private() {}\n\
             struct Hidden;\n",
        )]);
        let names: Vec<&str> = index
            .get_exports(&paths[0])
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        for expected in ["foo", "Bar", "Baz", "Quux", "Alias", "K", "S"] {
            assert!(
                names.contains(&expected),
                "missing export {expected} — got {names:?}"
            );
        }
        assert!(!names.contains(&"private"));
        assert!(!names.contains(&"Hidden"));
    }

    #[test]
    fn indexes_rust_crate_root_under_only_the_dirs_holding_a_root() {
        let (_dir, index, paths) = build_index(&[("src/lib.rs", "mod a;"), ("src/a.rs", ""), ("other/b.rs", "")]);
        let src = paths[0].parent().unwrap();
        assert!(index.indexes_rust_crate_root_under(src));
        assert!(!index.indexes_rust_crate_root_under(paths[2].parent().unwrap()));
    }

    #[test]
    fn rust_pub_mod_uses_module_kind() {
        let (_dir, index, paths) = build_index(&[
            ("lib.rs", "pub mod util;\n"),
            ("util.rs", "pub fn helper() {}\n"),
        ]);
        let exports = index.get_exports(&paths[0]);
        assert_eq!(exports.len(), 1);
        assert_eq!(exports[0].name, "util");
        assert_eq!(exports[0].kind, ExportKind::Module);
    }

    #[test]
    fn rust_resolves_use_crate_path_and_links_usage() {
        let (_dir, index, paths) = build_index(&[
            ("lib.rs", "pub mod util;\npub use crate::util::helper;\n"),
            ("util.rs", "pub fn helper() {}\n"),
            (
                "app.rs",
                "use crate::util::helper;\nfn main() { helper(); }\n",
            ),
        ]);
        let util = &paths[1];
        let app = &paths[2];

        let imports = index.get_imports(app);
        let named: Vec<&ImportedSymbol> = imports
            .iter()
            .filter(|i| i.imported_name == "helper")
            .collect();
        assert_eq!(named.len(), 1, "imports: {imports:?}");
        assert_eq!(named[0].source_path.as_ref(), Some(util));

        let usages = index.get_usages(util, "helper");
        let importers: Vec<&Path> = usages.iter().map(|u| u.importer.as_path()).collect();
        assert!(importers.contains(&app.as_path()));
    }

    #[test]
    fn rust_pub_use_emits_reexport_symbol() {
        let (_dir, index, paths) = build_index(&[
            ("lib.rs", "pub mod util;\npub use crate::util::helper;\n"),
            ("util.rs", "pub fn helper() {}\n"),
        ]);
        let reexports: Vec<&ExportedSymbol> = index
            .get_exports(&paths[0])
            .iter()
            .filter(|e| e.kind == ExportKind::ReExport)
            .collect();
        assert_eq!(reexports.len(), 1);
        assert_eq!(reexports[0].name, "helper");
        assert_eq!(
            reexports[0].reexport_source.as_deref(),
            Some("crate::util::helper")
        );
    }

    #[test]
    fn rust_private_module_is_not_exported() {
        let (_dir, index, paths) = build_index(&[
            ("lib.rs", "mod util;\n"),
            ("util.rs", "pub fn helper() {}\n"),
        ]);
        let exports = index.get_exports(&paths[0]);
        assert!(
            exports.iter().all(|e| e.kind != ExportKind::Module),
            "unexpected module export: {exports:?}"
        );
    }

    #[test]
    fn rust_use_super_resolves_to_parent_module() {
        let (_dir, index, paths) = build_index(&[
            ("lib.rs", "pub mod a;\n"),
            ("a.rs", "pub mod b;\npub fn sibling() {}\n"),
            ("a/b.rs", "use super::sibling;\nfn call() { sibling(); }\n"),
        ]);
        let a_rs = &paths[1];
        let b_rs = &paths[2];
        let imports = index.get_imports(b_rs);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].imported_name, "sibling");
        assert_eq!(imports[0].source_path.as_ref(), Some(a_rs));
    }

    #[test]
    fn rust_use_aliased_import_translates_names() {
        let (_dir, index, paths) = build_index(&[
            ("lib.rs", "pub mod util;\n"),
            ("util.rs", "pub fn helper() {}\n"),
            ("app.rs", "use crate::util::helper as h;\n"),
        ]);
        let imports = index.get_imports(&paths[2]);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].imported_name, "helper");
        assert_eq!(imports[0].local_name, "h");
        assert_eq!(imports[0].source_path.as_ref(), Some(&paths[1]));

        assert_eq!(index.get_usages(&paths[1], "helper").len(), 1);
        assert!(index.get_usages(&paths[1], "h").is_empty());
    }

    #[test]
    fn rust_external_crate_uses_stay_unresolved() {
        let (_dir, index, paths) =
            build_index(&[("lib.rs", "use serde::Deserialize;\npub fn _noop() {}\n")]);
        let imports = index.get_imports(&paths[0]);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].imported_name, "Deserialize");
        assert!(imports[0].source_path.is_none());
    }

    #[test]
    fn rust_enum_decls_collects_flags_of_files_passing_the_line_prefilter() {
        let (_dir, index, paths) = build_index(&[
            ("lib.rs", "#[non_exhaustive]\npub enum E { A }\n"),
            // Fails `source_declares_enum`: no line opens with `enum ` or
            // `pub… enum `.
            ("attr.rs", "#[derive(Debug)] enum Mode { A, B }\n"),
        ]);
        let decls: Vec<_> = index.rust_enum_decls().collect();
        assert_eq!(decls.len(), 1, "only lib.rs passes the prefilter: {decls:?}");
        let (path, enums) = decls[0];
        assert_eq!(path, paths[0]);
        assert_eq!(enums.len(), 1);
        assert_eq!(
            enums.get("E"),
            Some(&crate::project::EnumDecl {
                non_exhaustive: true,
                cfg_gated: false,
            })
        );
    }

    #[test]
    fn rust_use_wildcard_is_namespace_kind() {
        let (_dir, index, paths) = build_index(&[
            ("lib.rs", "pub mod util;\n"),
            ("util.rs", "pub fn a() {}\npub fn b() {}\n"),
            ("app.rs", "use crate::util::*;\n"),
        ]);
        let imports = index.get_imports(&paths[2]);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].kind, ImportKind::Namespace);
        assert_eq!(imports[0].imported_name, "*");
    }

    #[test]
    fn tsconfig_paths_resolves_alias() {
        let dir = TempDir::new().unwrap();
        // Create tsconfig.json with path alias
        let tsconfig = r#"{
            "compilerOptions": {
                "baseUrl": ".",
                "paths": {
                    "@/*": ["src/*"]
                }
            }
        }"#;
        fs::write(dir.path().join("tsconfig.json"), tsconfig).unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/utils.ts"),
            "export function helper() {}",
        )
        .unwrap();
        fs::write(
            dir.path().join("app.ts"),
            "import { helper } from '@/utils';",
        )
        .unwrap();

        let utils_path = dir.path().join("src/utils.ts");
        let app_path = dir.path().join("app.ts");

        let sources = [
            SourceFile {
                path: utils_path.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: app_path.clone(),
                language: Language::TypeScript,
            },
        ];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);

        let utils_canon = fs::canonicalize(&utils_path).unwrap();
        let app_canon = fs::canonicalize(&app_path).unwrap();

        let imports = index.get_imports(&app_canon);
        assert_eq!(imports.len(), 1, "imports: {imports:?}");
        assert_eq!(imports[0].source_path.as_ref(), Some(&utils_canon));
    }

    /// Build a create-vue "solution-style" project: `frontend/tsconfig.json` is
    /// a solution config with no `paths`, referencing `tsconfig.app.json` (which
    /// declares `@/*` → `./src/*`) and an absent `tsconfig.node.json`.
    /// `frontend/src/stores/auth.ts` exports `useAuthStore` (imported via `@/`)
    /// and `orphan` (imported by nobody); `frontend/src/components/Sidebar.ts`
    /// imports `useAuthStore` through the `@/` alias.
    #[cfg(test)]
    fn build_create_vue_index() -> (TempDir, ImportIndex, PathBuf, PathBuf) {
        let dir = TempDir::new().unwrap();
        let frontend = dir.path().join("frontend");
        fs::create_dir_all(frontend.join("src/stores")).unwrap();
        fs::create_dir_all(frontend.join("src/components")).unwrap();
        fs::write(
            frontend.join("tsconfig.json"),
            r#"{ "files": [], "references": [{ "path": "./tsconfig.node.json" }, { "path": "./tsconfig.app.json" }] }"#,
        )
        .unwrap();
        fs::write(
            frontend.join("tsconfig.app.json"),
            r#"{ "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
        )
        .unwrap();
        let store = frontend.join("src/stores/auth.ts");
        fs::write(
            &store,
            "export const useAuthStore = () => ({});\nexport const orphan = 1;\n",
        )
        .unwrap();
        let sidebar = frontend.join("src/components/Sidebar.ts");
        fs::write(
            &sidebar,
            "import { useAuthStore } from '@/stores/auth';\nexport const used = useAuthStore;\n",
        )
        .unwrap();

        let sources = [
            SourceFile {
                path: store.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: sidebar.clone(),
                language: Language::TypeScript,
            },
        ];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);
        let store_canon = fs::canonicalize(&store).unwrap();
        let sidebar_canon = fs::canonicalize(&sidebar).unwrap();
        (dir, index, store_canon, sidebar_canon)
    }

    // Regression for #7684: a create-vue solution-style root `tsconfig.json`
    // carries no `paths` — the `@/*` → `./src/*` alias lives in the referenced
    // `tsconfig.app.json`. The import-graph resolver must follow `references` so
    // `@/stores/auth` resolves to `src/stores/auth.ts`, keeping `useAuthStore`
    // (imported only via `@/`) cross-file used rather than dead.
    #[test]
    fn references_solution_style_at_alias_resolves() {
        let (_dir, index, store_canon, sidebar_canon) = build_create_vue_index();

        let imp = index
            .get_imports(&sidebar_canon)
            .iter()
            .find(|i| i.specifier == "@/stores/auth")
            .expect("@/stores/auth import must be indexed")
            .source_path
            .clone();
        assert_eq!(
            imp.as_ref(),
            Some(&store_canon),
            "@/* must resolve through the referenced tsconfig.app.json",
        );
        assert!(
            !index.get_usages(&store_canon, "useAuthStore").is_empty(),
            "useAuthStore is imported via @/ and must not be dead",
        );
    }

    // Negative-space guard for #7684: following `references` must not blanket
    // resolve every export in the referenced project as used. An export imported
    // by nobody stays dead.
    #[test]
    fn references_solution_style_keeps_genuinely_unused_export_dead() {
        let (_dir, index, store_canon, _sidebar_canon) = build_create_vue_index();

        assert!(
            index.get_usages(&store_canon, "orphan").is_empty(),
            "an export imported by nobody must stay dead under the references alias",
        );
    }

    // #7684 correctness: a referenced config in a SUBDIRECTORY has its `paths`
    // resolved against its OWN dir, not the referrer's. `@app/*` → `./src/*`
    // declared in `packages/app/tsconfig.json` must map to `packages/app/src/*`,
    // so `@app/lib` (imported from a file governed by the root resolver)
    // resolves to `packages/app/src/lib.ts`.
    #[test]
    fn references_paths_resolve_relative_to_referenced_config_own_dir() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("packages/app");
        fs::create_dir_all(app.join("src")).unwrap();
        fs::write(
            dir.path().join("tsconfig.json"),
            r#"{ "files": [], "references": [{ "path": "./packages/app" }] }"#,
        )
        .unwrap();
        fs::write(
            app.join("tsconfig.json"),
            r#"{ "compilerOptions": { "paths": { "@app/*": ["./src/*"] } } }"#,
        )
        .unwrap();
        let lib = app.join("src/lib.ts");
        fs::write(&lib, "export const helper = 1;\n").unwrap();
        let consumer = dir.path().join("consumer.ts");
        fs::write(
            &consumer,
            "import { helper } from '@app/lib';\nexport const used = helper;\n",
        )
        .unwrap();

        let sources = [
            SourceFile {
                path: lib.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: consumer.clone(),
                language: Language::TypeScript,
            },
        ];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);
        let lib_canon = fs::canonicalize(&lib).unwrap();
        let consumer_canon = fs::canonicalize(&consumer).unwrap();

        let imp = index
            .get_imports(&consumer_canon)
            .iter()
            .find(|i| i.specifier == "@app/lib")
            .expect("@app/lib import must be indexed")
            .source_path
            .clone();
        assert_eq!(
            imp.as_ref(),
            Some(&lib_canon),
            "referenced config `paths` must resolve against its own dir (packages/app/src)",
        );
    }

    /// Build a Nuxt-shaped project: a `nuxt.config.ts` at the root, a
    /// `directives/CodeHighlight.ts` default-exporting a value, a
    /// `service/NodeService.ts` exporting `getData` (and `dead_export`), and a
    /// `plugins/app.ts` importing both via Nuxt's built-in `~/` and `@/`
    /// project-root aliases.
    #[cfg(test)]
    fn build_nuxt_index() -> (TempDir, ImportIndex, PathBuf, PathBuf, PathBuf) {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("nuxt.config.ts"), "export default {};\n").unwrap();
        fs::create_dir_all(dir.path().join("directives")).unwrap();
        fs::create_dir_all(dir.path().join("service")).unwrap();
        fs::create_dir_all(dir.path().join("plugins")).unwrap();
        let directive = dir.path().join("directives/CodeHighlight.ts");
        fs::write(
            &directive,
            "const CodeHighlight = {};\nexport default CodeHighlight;\n",
        )
        .unwrap();
        let service = dir.path().join("service/NodeService.ts");
        fs::write(
            &service,
            "export const getData = () => [];\nexport const dead_export = () => [];\n",
        )
        .unwrap();
        let plugin = dir.path().join("plugins/app.ts");
        fs::write(
            &plugin,
            "import CodeHighlight from '~/directives/CodeHighlight';\nimport { getData } from '@/service/NodeService';\nexport const used = [CodeHighlight, getData];\n",
        )
        .unwrap();
        let sources = [
            SourceFile {
                path: directive.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: service.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: plugin.clone(),
                language: Language::TypeScript,
            },
        ];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);
        let directive_canon = fs::canonicalize(&directive).unwrap();
        let service_canon = fs::canonicalize(&service).unwrap();
        let plugin_canon = fs::canonicalize(&plugin).unwrap();
        (dir, index, directive_canon, service_canon, plugin_canon)
    }

    // Regression for #6832: in a Nuxt project the built-in `~/` and `@/` aliases
    // map to the project root, so `~/directives/CodeHighlight` resolves to
    // `directives/CodeHighlight.ts` and `@/service/NodeService` to
    // `service/NodeService.ts`. The synthesized aliases must link the importer
    // and keep the default + `getData` exports cross-file used (not dead).
    #[test]
    fn nuxt_tilde_and_at_aliases_resolve_when_nuxt_detected() {
        let (_dir, index, directive_canon, service_canon, plugin_canon) = build_nuxt_index();

        let tilde = index
            .get_imports(&plugin_canon)
            .iter()
            .find(|i| i.specifier == "~/directives/CodeHighlight")
            .expect("~/directives/CodeHighlight import must be indexed")
            .source_path
            .clone();
        assert_eq!(
            tilde.as_ref(),
            Some(&directive_canon),
            "~/* must resolve to <root>/* in a Nuxt project"
        );
        let at = index
            .get_imports(&plugin_canon)
            .iter()
            .find(|i| i.specifier == "@/service/NodeService")
            .expect("@/service/NodeService import must be indexed")
            .source_path
            .clone();
        assert_eq!(
            at.as_ref(),
            Some(&service_canon),
            "@/* must resolve to <root>/* in a Nuxt project"
        );
        assert!(
            !index.get_usages(&directive_canon, "default").is_empty(),
            "the default export must record a cross-file usage via the ~/ alias"
        );
        assert!(
            !index.get_usages(&service_canon, "getData").is_empty(),
            "getData must record a cross-file usage via the @/ alias"
        );
    }

    // Negative-space guard for #6832: an export that nothing imports stays dead
    // even when the Nuxt aliases are active. The alias must not blanket-resolve
    // every export in the Nuxt root as used.
    #[test]
    fn nuxt_alias_keeps_genuinely_unused_export_dead() {
        let (_dir, index, _directive_canon, service_canon, _plugin_canon) = build_nuxt_index();

        assert!(
            index.get_usages(&service_canon, "dead_export").is_empty(),
            "an export imported by nobody must stay dead under the Nuxt aliases"
        );
    }

    // Negative-space guard for #6832: the `~/*` and `@/*` synthesis is gated on
    // the Nuxt signal (a `nuxt.config.*` file). A project without it must not
    // synthesize the aliases, so a `~/...` specifier stays unresolved here.
    #[test]
    fn nuxt_alias_not_resolved_without_nuxt_signal() {
        let dir = TempDir::new().unwrap();
        // No nuxt.config.*: not a Nuxt project.
        fs::create_dir_all(dir.path().join("directives")).unwrap();
        let directive = dir.path().join("directives/CodeHighlight.ts");
        fs::write(
            &directive,
            "const CodeHighlight = {};\nexport default CodeHighlight;\n",
        )
        .unwrap();
        let consumer = dir.path().join("consumer.ts");
        fs::write(
            &consumer,
            "import CodeHighlight from '~/directives/CodeHighlight';\nexport const used = CodeHighlight;\n",
        )
        .unwrap();
        let sources = [
            SourceFile {
                path: directive.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: consumer.clone(),
                language: Language::TypeScript,
            },
        ];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);
        let consumer_canon = fs::canonicalize(&consumer).unwrap();

        let imp = index
            .get_imports(&consumer_canon)
            .iter()
            .find(|i| i.specifier == "~/directives/CodeHighlight")
            .expect("~/directives/CodeHighlight import must be indexed");
        assert!(
            imp.source_path.is_none(),
            "~/* must not alias-resolve in a non-Nuxt project"
        );
    }

    /// Build a plain Vite Vue/React-shaped project: a `vite.config.js` at the
    /// root, **no** `tsconfig.json`, an export under `src/service/`, and a
    /// plain `.js` consumer under `src/utils/` reaching it exclusively via the
    /// create-vue `@/…` alias. Mirrors the `newbee-mall-vue3-app` repro.
    #[cfg(test)]
    fn build_vite_index() -> (TempDir, ImportIndex, PathBuf, PathBuf) {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("vite.config.js"), "export default {};\n").unwrap();
        fs::create_dir_all(dir.path().join("src/service")).unwrap();
        fs::create_dir_all(dir.path().join("src/utils")).unwrap();
        let service = dir.path().join("src/service/order.js");
        fs::write(
            &service,
            "export const createOrder = () => {};\nexport const dead_export = () => {};\n",
        )
        .unwrap();
        // A plain `.js` consumer (not `.vue`): the FP is pure alias resolution,
        // not a Vue-SFC parse gap.
        let consumer = dir.path().join("src/utils/axios.js");
        fs::write(
            &consumer,
            "import { createOrder } from '@/service/order';\nexport const used = createOrder;\n",
        )
        .unwrap();
        let sources = [
            SourceFile {
                path: service.clone(),
                language: Language::JavaScript,
            },
            SourceFile {
                path: consumer.clone(),
                language: Language::JavaScript,
            },
        ];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);
        let service_canon = fs::canonicalize(&service).unwrap();
        let consumer_canon = fs::canonicalize(&consumer).unwrap();
        (dir, index, service_canon, consumer_canon)
    }

    // Regression for #7827: a plain Vite project (a `vite.config.*`, no
    // `tsconfig`) maps `@` to `<root>/src` by the create-vue convention, so
    // `@/service/order` resolves to `src/service/order.js`. The synthesized
    // alias must link the importer and keep `createOrder` cross-file used
    // (not dead), while `dead_export` — imported by nobody — stays dead.
    #[test]
    fn vite_at_alias_resolves_to_src_when_vite_detected() {
        let (_dir, index, service_canon, consumer_canon) = build_vite_index();

        let at = index
            .get_imports(&consumer_canon)
            .iter()
            .find(|i| i.specifier == "@/service/order")
            .expect("@/service/order import must be indexed")
            .source_path
            .clone();
        assert_eq!(
            at.as_ref(),
            Some(&service_canon),
            "@/* must resolve to <root>/src/* in a Vite project"
        );
        assert!(
            !index.get_usages(&service_canon, "createOrder").is_empty(),
            "createOrder must record a cross-file usage via the @/ alias"
        );
        assert!(
            index.get_usages(&service_canon, "dead_export").is_empty(),
            "an export imported by nobody must stay dead under the Vite alias"
        );
    }

    // #7827: a `vitest.config.*` is also a Vite signal (a Vitest setup reuses
    // Vite's `resolve.alias`), so `@/*` → `<root>/src/*` is synthesized there
    // too, even with no `vite.config.*` and no `tsconfig`.
    #[test]
    fn vite_at_alias_resolves_under_vitest_config_signal() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("vitest.config.ts"), "export default {};\n").unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        let helper = dir.path().join("src/helper.ts");
        fs::write(&helper, "export const helper = () => {};\n").unwrap();
        let consumer = dir.path().join("src/consumer.ts");
        fs::write(
            &consumer,
            "import { helper } from '@/helper';\nexport const used = helper;\n",
        )
        .unwrap();
        let sources = [
            SourceFile {
                path: helper.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: consumer.clone(),
                language: Language::TypeScript,
            },
        ];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);
        let helper_canon = fs::canonicalize(&helper).unwrap();
        let consumer_canon = fs::canonicalize(&consumer).unwrap();

        let at = index
            .get_imports(&consumer_canon)
            .iter()
            .find(|i| i.specifier == "@/helper")
            .expect("@/helper import must be indexed")
            .source_path
            .clone();
        assert_eq!(
            at.as_ref(),
            Some(&helper_canon),
            "@/* must resolve to <root>/src/* under a vitest.config signal"
        );
    }

    // Negative-space guard for #7827: the `@/*` → `src/*` synthesis is gated on
    // the Vite signal (a `vite.config.*`/`vitest.config.*` file). Without it a
    // project is not treated as Vite, so an `@/...` specifier stays unresolved.
    #[test]
    fn vite_at_alias_not_resolved_without_vite_signal() {
        let dir = TempDir::new().unwrap();
        // No vite.config.*: not a Vite project.
        fs::create_dir_all(dir.path().join("src/service")).unwrap();
        let service = dir.path().join("src/service/order.js");
        fs::write(&service, "export const createOrder = () => {};\n").unwrap();
        let consumer = dir.path().join("src/utils/axios.js");
        fs::create_dir_all(dir.path().join("src/utils")).unwrap();
        fs::write(
            &consumer,
            "import { createOrder } from '@/service/order';\nexport const used = createOrder;\n",
        )
        .unwrap();
        let sources = [
            SourceFile {
                path: service.clone(),
                language: Language::JavaScript,
            },
            SourceFile {
                path: consumer.clone(),
                language: Language::JavaScript,
            },
        ];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);
        let consumer_canon = fs::canonicalize(&consumer).unwrap();

        let imp = index
            .get_imports(&consumer_canon)
            .iter()
            .find(|i| i.specifier == "@/service/order")
            .expect("@/service/order import must be indexed");
        assert!(
            imp.source_path.is_none(),
            "@/* must not alias-resolve in a non-Vite project"
        );
    }

    // Negative-space guard for #7827: the synthetic `@/*` → `src/*` wins only
    // when its expansion names an indexed file. An `@/…` specifier with no such
    // file (a project that maps `@` elsewhere) stays unresolved — no wrong edge.
    #[test]
    fn vite_at_alias_nonexistent_target_creates_no_edge() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("vite.config.js"), "export default {};\n").unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        let consumer = dir.path().join("src/main.js");
        fs::write(
            &consumer,
            "import { thing } from '@/does/not/exist';\nexport const used = thing;\n",
        )
        .unwrap();
        let sources = [SourceFile {
            path: consumer.clone(),
            language: Language::JavaScript,
        }];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);
        let consumer_canon = fs::canonicalize(&consumer).unwrap();

        let imp = index
            .get_imports(&consumer_canon)
            .iter()
            .find(|i| i.specifier == "@/does/not/exist")
            .expect("the @/ import must be indexed");
        assert!(
            imp.source_path.is_none(),
            "@/* to a non-existent target must create no edge"
        );
    }

    // Precedence guard for #7827: an explicit `tsconfig` `paths` `@/*` mapping
    // takes precedence over the Vite synthetic. Here `@/*` → `./app/*`, so
    // `@/real` resolves under `app/`; `@/decoy` (present only under `src/`)
    // stays unresolved because the synthetic never overrides the explicit
    // mapping — it would otherwise wrongly resolve to `src/decoy`.
    #[test]
    fn vite_synthesis_yields_to_explicit_tsconfig_at_alias() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("vite.config.js"), "export default {};\n").unwrap();
        fs::write(
            dir.path().join("tsconfig.json"),
            r#"{ "compilerOptions": { "paths": { "@/*": ["./app/*"] } } }"#,
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("app")).unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        let real = dir.path().join("app/real.ts");
        fs::write(&real, "export const realThing = 1;\n").unwrap();
        let decoy = dir.path().join("src/decoy.ts");
        fs::write(&decoy, "export const decoyThing = 1;\n").unwrap();
        let consumer = dir.path().join("app/main.ts");
        fs::write(
            &consumer,
            "import { realThing } from '@/real';\nimport { decoyThing } from '@/decoy';\nexport const used = [realThing, decoyThing];\n",
        )
        .unwrap();
        let sources = [
            SourceFile {
                path: real.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: decoy.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: consumer.clone(),
                language: Language::TypeScript,
            },
        ];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);
        let real_canon = fs::canonicalize(&real).unwrap();
        let consumer_canon = fs::canonicalize(&consumer).unwrap();

        let real_at = index
            .get_imports(&consumer_canon)
            .iter()
            .find(|i| i.specifier == "@/real")
            .expect("@/real import must be indexed")
            .source_path
            .clone();
        assert_eq!(
            real_at.as_ref(),
            Some(&real_canon),
            "explicit tsconfig @/* → app/* must resolve @/real under app/"
        );
        let decoy_at = index
            .get_imports(&consumer_canon)
            .iter()
            .find(|i| i.specifier == "@/decoy")
            .expect("@/decoy import must be indexed");
        assert!(
            decoy_at.source_path.is_none(),
            "the Vite synthetic must not override tsconfig @ to resolve @/decoy under src/"
        );
    }

    // Precedence guard for #7827: a Nuxt root maps `@/*` to the project root,
    // not `src/`. Even when a `vite.config.*` is also present (Nuxt runs on
    // Vite), the Nuxt `@/*` → `<root>/*` mapping wins, so `@/service/thing`
    // resolves to `<root>/service/thing.ts`, never the `src/` decoy.
    #[test]
    fn nuxt_at_alias_beats_vite_synthesis_when_both_signals_present() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("nuxt.config.ts"), "export default {};\n").unwrap();
        fs::write(dir.path().join("vite.config.ts"), "export default {};\n").unwrap();
        fs::create_dir_all(dir.path().join("service")).unwrap();
        fs::create_dir_all(dir.path().join("src/service")).unwrap();
        let root_service = dir.path().join("service/thing.ts");
        fs::write(&root_service, "export const fromRoot = 1;\n").unwrap();
        let src_decoy = dir.path().join("src/service/thing.ts");
        fs::write(&src_decoy, "export const fromSrc = 1;\n").unwrap();
        let consumer = dir.path().join("plugins/app.ts");
        fs::create_dir_all(dir.path().join("plugins")).unwrap();
        fs::write(
            &consumer,
            "import { fromRoot } from '@/service/thing';\nexport const used = fromRoot;\n",
        )
        .unwrap();
        let sources = [
            SourceFile {
                path: root_service.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: src_decoy.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: consumer.clone(),
                language: Language::TypeScript,
            },
        ];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);
        let root_service_canon = fs::canonicalize(&root_service).unwrap();
        let consumer_canon = fs::canonicalize(&consumer).unwrap();

        let at = index
            .get_imports(&consumer_canon)
            .iter()
            .find(|i| i.specifier == "@/service/thing")
            .expect("@/service/thing import must be indexed")
            .source_path
            .clone();
        assert_eq!(
            at.as_ref(),
            Some(&root_service_canon),
            "Nuxt @/* → <root>/* must win over the Vite @/* → src/* synthesis"
        );
    }

    /// Build an epic-stack-shaped project: a `package.json` with an `"imports"`
    /// field declaring `#`-prefixed subpath aliases, an export under `app/`, and
    /// an importer that reaches it exclusively via a `#app/*` specifier (with the
    /// `.ts` extension, as epic-stack writes it). A `tsconfig.json` whose
    /// `extends` names an absent package is written too: it makes oxc's own
    /// `imports` resolution fail for the whole scope (the real epic-stack
    /// failure mode), so the in-process alias is what must resolve the specifier.
    #[cfg(test)]
    fn build_subpath_imports_index(pkg_json: &str) -> (TempDir, ImportIndex, PathBuf, PathBuf) {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("package.json"), pkg_json).unwrap();
        fs::write(
            dir.path().join("tsconfig.json"),
            r#"{ "extends": ["@epic-web/config/typescript"] }"#,
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("app/utils")).unwrap();
        fs::create_dir_all(dir.path().join("app/routes")).unwrap();
        let auth = dir.path().join("app/utils/auth.server.ts");
        fs::write(
            &auth,
            "export async function requireUserId() {}\nexport function unusedHelper() {}\n",
        )
        .unwrap();
        let route = dir.path().join("app/routes/profile.tsx");
        fs::write(
            &route,
            "import { requireUserId } from '#app/utils/auth.server.ts';\nexport const used = requireUserId;\n",
        )
        .unwrap();
        let sources = [
            SourceFile {
                path: auth.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: route.clone(),
                language: Language::Tsx,
            },
        ];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);
        let auth_canon = fs::canonicalize(&auth).unwrap();
        let route_canon = fs::canonicalize(&route).unwrap();
        (dir, index, auth_canon, route_canon)
    }

    // Regression for #2228: Node.js `package.json` `"imports"` subpath aliases
    // (`"#app/*": "./app/*"`) must resolve `#app/...` specifiers to their physical
    // path so an export imported only via the alias is not flagged dead.
    #[test]
    fn subpath_imports_alias_resolves_hash_specifier() {
        let (_dir, index, auth_canon, route_canon) = build_subpath_imports_index(
            r##"{"name":"epic-stack","imports":{"#app/*":"./app/*","#tests/*":"./tests/*"}}"##,
        );

        let imp = index
            .get_imports(&route_canon)
            .iter()
            .find(|i| i.specifier == "#app/utils/auth.server.ts")
            .expect("#app/* import must be indexed");
        assert_eq!(
            imp.source_path.as_ref(),
            Some(&auth_canon),
            "#app/* must resolve to ./app/* via package.json imports"
        );
        assert!(
            !index.get_usages(&auth_canon, "requireUserId").is_empty(),
            "requireUserId must record a cross-file usage via the #app alias"
        );
    }

    // Negative-space guard for #2228: an export imported by nobody stays dead even
    // when the subpath-imports alias is active — the alias resolves edges, it does
    // not blanket-mark every export in the aliased tree as used.
    #[test]
    fn subpath_imports_alias_keeps_genuinely_unused_export_dead() {
        let (_dir, index, auth_canon, _route_canon) = build_subpath_imports_index(
            r##"{"name":"epic-stack","imports":{"#app/*":"./app/*"}}"##,
        );

        assert!(
            index.get_usages(&auth_canon, "unusedHelper").is_empty(),
            "an export imported by nobody must stay dead under the #app alias"
        );
    }

    // Negative-space guard for #2228: a `#`-specifier with no matching `imports`
    // entry must stay unresolved (no spurious edge, no crash). Here `imports`
    // declares only `#app/*`, so `#missing/x` finds no mapping.
    #[test]
    fn subpath_imports_unmapped_hash_specifier_stays_unresolved() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r##"{"name":"app","imports":{"#app/*":"./app/*"}}"##,
        )
        .unwrap();
        fs::write(
            dir.path().join("tsconfig.json"),
            r#"{ "extends": ["@epic-web/config/typescript"] }"#,
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("app")).unwrap();
        let target = dir.path().join("app/x.ts");
        fs::write(&target, "export const x = 1;\n").unwrap();
        let consumer = dir.path().join("app/consumer.ts");
        fs::write(
            &consumer,
            "import { x } from '#missing/x';\nexport const used = x;\n",
        )
        .unwrap();
        let sources = [
            SourceFile {
                path: target.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: consumer.clone(),
                language: Language::TypeScript,
            },
        ];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);
        let consumer_canon = fs::canonicalize(&consumer).unwrap();

        let imp = index
            .get_imports(&consumer_canon)
            .iter()
            .find(|i| i.specifier == "#missing/x")
            .expect("#missing/x import must be indexed");
        assert!(
            imp.source_path.is_none(),
            "a #-specifier with no matching imports entry must stay unresolved"
        );
    }

    // #2228: the exact-key form of subpath imports (`"#config": "./app/config.ts"`)
    // resolves the non-wildcard specifier to its physical target.
    #[test]
    fn subpath_imports_exact_key_resolves() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r##"{"name":"app","imports":{"#config":"./app/config.ts"}}"##,
        )
        .unwrap();
        fs::write(
            dir.path().join("tsconfig.json"),
            r#"{ "extends": ["@epic-web/config/typescript"] }"#,
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("app")).unwrap();
        let config = dir.path().join("app/config.ts");
        fs::write(&config, "export const setting = 1;\n").unwrap();
        let consumer = dir.path().join("app/consumer.ts");
        fs::write(
            &consumer,
            "import { setting } from '#config';\nexport const used = setting;\n",
        )
        .unwrap();
        let sources = [
            SourceFile {
                path: config.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: consumer.clone(),
                language: Language::TypeScript,
            },
        ];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);
        let config_canon = fs::canonicalize(&config).unwrap();
        let consumer_canon = fs::canonicalize(&consumer).unwrap();

        let imp = index
            .get_imports(&consumer_canon)
            .iter()
            .find(|i| i.specifier == "#config")
            .expect("#config import must be indexed");
        assert_eq!(
            imp.source_path.as_ref(),
            Some(&config_canon),
            "exact-key subpath import must resolve to its target file"
        );
    }

    // #7042: `import.meta.glob('./modules/*.ts')` registers a namespace-import
    // edge to every project file the pattern matches (all their exports live),
    // resolved relative to the calling file. `*` stays within one path segment,
    // so nested files are not matched.
    #[test]
    fn import_meta_glob_registers_namespace_edges() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src/modules/nested")).unwrap();
        let main = dir.path().join("src/main.ts");
        fs::write(
            &main,
            "const m = import.meta.glob('./modules/*.ts', { eager: true });\n",
        )
        .unwrap();
        let a = dir.path().join("src/modules/a.ts");
        fs::write(&a, "export const x = 1;\n").unwrap();
        let b = dir.path().join("src/modules/b.ts");
        fs::write(&b, "export const y = 1;\n").unwrap();
        let nested = dir.path().join("src/modules/nested/c.ts");
        fs::write(&nested, "export const z = 1;\n").unwrap();

        let sources = [
            SourceFile {
                path: main,
                language: Language::TypeScript,
            },
            SourceFile {
                path: a.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: b.clone(),
                language: Language::TypeScript,
            },
            SourceFile {
                path: nested.clone(),
                language: Language::TypeScript,
            },
        ];
        let refs: Vec<&SourceFile> = sources.iter().collect();
        let index = ImportIndex::build(&refs);

        assert!(
            index.is_namespace_imported(&fs::canonicalize(&a).unwrap()),
            "a.ts is matched by the glob"
        );
        assert!(
            index.is_namespace_imported(&fs::canonicalize(&b).unwrap()),
            "b.ts is matched by the glob"
        );
        assert!(
            !index.is_namespace_imported(&fs::canonicalize(&nested).unwrap()),
            "nested c.ts must not be matched by single-segment `*.ts`"
        );
    }

    // #7720: `import.meta.glob(pattern)` is lazy unless its call says otherwise —
    // Vite expands the default form to a map of `() => import(…)` thunks, so each
    // matched module is a deferred, code-split load and its edge is tagged
    // dynamic. Only `{ eager: true }` and `globEager` expand to static namespace
    // imports evaluated with the importer. An options argument that is not a
    // literal `eager: true` cannot promise eager evaluation, so it stays lazy.
    #[test]
    fn glob_edge_is_dynamic_unless_the_call_is_eager() {
        for (call, want_dynamic) in [
            ("import.meta.glob('./modules/*.ts')", true),
            ("import.meta.glob('./modules/*.ts', { eager: false })", true),
            ("import.meta.glob('./modules/*.ts', opts)", true),
            ("import.meta.glob('./modules/*.ts', { eager: true })", false),
            (
                "import.meta.glob('./modules/*.ts', { 'eager': true })",
                false,
            ),
            ("import.meta.globEager('./modules/*.ts')", false),
        ] {
            let main_src = format!("declare const opts: any;\nexport const m = {call};\n");
            let (_dir, index, paths) = build_index(&[
                ("main.ts", &main_src),
                ("modules/a.ts", "export const x = 1;\n"),
            ]);
            let edge = index
                .get_imports(&paths[0])
                .iter()
                .find(|i| i.source_path.as_ref() == Some(&paths[1]))
                .unwrap_or_else(|| panic!("`{call}` must register an edge to modules/a.ts"));
            assert_eq!(
                edge.is_dynamic, want_dynamic,
                "`{call}` must expand to is_dynamic={want_dynamic} edges"
            );
        }
    }

    // =======================================================================
    // Differential test: the oxc extractor must produce a byte-exact
    // `FileExtract` (same elements, same order, same line/column/offset) as the
    // tree-sitter path for TS/JS/TSX sources.
    // =======================================================================

    /// In-memory tree-sitter extraction mirroring `extract_for`'s TS/JS/TSX
    /// dispatch (no disk read, no canonicalization).
    fn extract_ts_treesitter(source: &str, lang: Language) -> FileExtract {
        let grammar: tree_sitter::Language = match lang {
            Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Language::TypeScript | Language::JavaScript => {
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
            }
            other => panic!("unexpected language {other:?}"),
        };
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&grammar).unwrap();
        let tree = parser.parse(source.as_bytes(), None).unwrap();
        let bytes = source.as_bytes();

        let mut exports = Vec::new();
        let mut imports = Vec::new();
        let mut calls = Vec::new();
        let mut dynamic_dirs = Vec::new();
        let mut glob_imports = Vec::new();
        let mut dom_tree_methods = DomTreeMethods::default();
        walk_tree(&tree, |node| match node.kind() {
            "import_statement" => extract_import(node, bytes, &mut imports),
            "export_statement" => extract_export(node, bytes, &mut exports),
            "new_expression" => extract_call(node, bytes, CallKind::New, &mut calls),
            "method_definition" => {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    .map(|n| n.trim_matches(['\'', '"', '`']))
                {
                    dom_tree_methods.record(name);
                }
            }
            "call_expression" => {
                if node
                    .child_by_field_name("function")
                    .is_some_and(|c| c.kind() == "import")
                {
                    extract_dynamic_import(node, bytes, &mut imports, &mut dynamic_dirs);
                } else {
                    extract_require(node, bytes, &mut imports);
                    extract_call(node, bytes, CallKind::Call, &mut calls);
                    extract_glob_import(node, bytes, &mut glob_imports);
                }
            }
            _ => {}
        });
        FileExtract {
            exports,
            imports,
            calls,
            dynamic_dirs,
            glob_imports,
            mod_decls: Vec::new(),
            declares_opaque_mods: false,
            module_augmentations: Vec::new(),
            dom_tree_methods,
            has_use_client: false,
            rust_enums: FxHashMap::default(),
        }
    }

    #[test]
    fn marks_primitive_literal_const_exports() {
        let extract = extract_ts_treesitter(
            "export const DEFAULT_SECRET = \"abc\";\n\
             export const COUNT = 42;\n\
             export const FLAG = true;\n\
             export const COMPUTED = process.env.X;\n\
             export const CALLED = getSecret();\n\
             export const TEMPL = `abc`;\n\
             export const BIG = 123n;\n\
             export function f() {}\n\
             export const { a, b } = obj;",
            Language::TypeScript,
        );
        let is_lit = |name: &str| {
            extract
                .exports
                .iter()
                .find(|e| e.name == name)
                .unwrap_or_else(|| panic!("missing export {name}"))
                .is_primitive_literal
        };
        // A const bound directly to a string / number / boolean literal.
        assert!(is_lit("DEFAULT_SECRET"));
        assert!(is_lit("COUNT"));
        assert!(is_lit("FLAG"));
        // A member access, call, template string, or BigInt is not a primitive
        // literal (BigInt mirrors the same-file `is_primitive_literal`, which has
        // no `BigIntLiteral` arm).
        assert!(!is_lit("COMPUTED"));
        assert!(!is_lit("CALLED"));
        assert!(!is_lit("TEMPL"));
        assert!(!is_lit("BIG"));
        // A function export, and a destructuring binding (no single attributable
        // value), are never primitive literals.
        assert!(!is_lit("f"));
        assert!(!is_lit("a"));
        assert!(!is_lit("b"));
    }

    #[test]
    fn marks_string_literal_const_exports() {
        let extract = extract_ts_treesitter(
            "export const CURRENCY = \"USD\";\n\
             export const TPL = `USD`;\n\
             export const TPL_SLOT = `a${x}`;\n\
             export const NUM = 42;\n\
             export const FLAG = true;\n\
             export let LET_STR = \"USD\";\n\
             export var VAR_STR = \"USD\";\n\
             export const CALLED = getCurrency();\n\
             export const { a } = obj;",
            Language::TypeScript,
        );
        let is_str_const = |name: &str| {
            extract
                .exports
                .iter()
                .find(|e| e.name == name)
                .unwrap_or_else(|| panic!("missing export {name}"))
                .is_string_literal_const
        };
        // A `const` bound to a string literal or a substitution-free template.
        assert!(is_str_const("CURRENCY"));
        assert!(is_str_const("TPL"));
        // A template with a `${}` slot, a number/boolean const, a `let`/`var`
        // binding, a call, and a destructuring binding are all excluded.
        assert!(!is_str_const("TPL_SLOT"));
        assert!(!is_str_const("NUM"));
        assert!(!is_str_const("FLAG"));
        assert!(!is_str_const("LET_STR"));
        assert!(!is_str_const("VAR_STR"));
        assert!(!is_str_const("CALLED"));
        assert!(!is_str_const("a"));
    }

    /// Every distinct case the oxc extractor must match, one source string each.
    const DIFF_CASES: &[&str] = &[
        // --- imports ---
        "import foo from './m';",
        "import * as ns from './m';",
        "import { a, b } from './m';",
        "import { a as b } from './m';",
        "import { a, b as c, d } from './m';",
        "import './side-effect';",
        "import {} from './empty';",
        "import def, { a, b as c } from './m';",
        "import def, * as ns from './m';",
        "import React from 'react';",
        // type-only imports (statement-level + per-specifier)
        "import type { T } from './t';",
        "import type Foo from './t';",
        "import { type T, value } from './t';",
        "import { type A as B } from './t';",
        "import type * as NS from './t';",
        // dynamic import / require
        "const x = import('./dyn');",
        "async function f() { const m = await import('./dyn'); return m; }",
        "const y = require('./req');",
        "const z = require('not-relative');",
        "notRequire('./nope');",
        // template-literal specifiers must be ignored by both (not StringLiteral)
        "const t = import(`./tpl`);",
        "const r = require(`./tpl`);",
        // interpolated template-literal dynamic import: both extractors record
        // the static directory prefix into `dynamic_dirs`, not into `imports`.
        "const d = import(`./locales/${lang}.ts`);",
        "const e = import(`../../compositions/src/${scope}/${name}`);",
        // `import.meta.glob` (Vite's glob import): both extractors record the
        // string-literal pattern(s) into `glob_imports`. Type arguments precede
        // the value pattern and must be skipped; the array form lists patterns.
        "const g1 = import.meta.glob('./mods/*.ts', { eager: true });",
        "const g2 = import.meta.glob<{ x: number }>('./mods/*.ts');",
        "const g3 = import.meta.globEager('./mods/*.ts');",
        "const g4 = import.meta.glob(['./a/*.ts', './b/*.ts']);",
        // a non-`import.meta` `.glob(...)` member call must be ignored by both.
        "const g5 = fg.glob('./mods/*.ts');",
        // glob eagerness is read from the options argument, and both extractors
        // must read it identically: an explicit `{ eager: false }`, a
        // string-literal `eager` key, an options value that is not an object
        // literal, a shorthand key, a computed key, and a non-literal `eager`
        // value. Everything that is not a literal `eager: true` stays lazy.
        "const g6 = import.meta.glob('./mods/*.ts', { eager: false });",
        "const g7 = import.meta.glob('./mods/*.ts', { 'eager': true });",
        "declare const opts: any; const g8 = import.meta.glob('./mods/*.ts', opts);",
        "declare const eager: boolean; const g9 = import.meta.glob('./mods/*.ts', { eager });",
        "const g10 = import.meta.glob('./mods/*.ts', { ['eager']: true });",
        "declare const flag: boolean; const g11 = import.meta.glob('./mods/*.ts', { eager: flag });",
        "const g12 = import.meta.glob(['./a/*.ts', './b/*.ts'], { eager: true });",
        "const g13 = import.meta.glob('./mods/*.ts', { eager: true, import: 'default' });",
        // an interleaved comment is a named child of the tree-sitter argument
        // list but never an oxc `Argument`: both extractors must still read the
        // pattern and the options from the same argument positions.
        "const g14 = import.meta.glob('./mods/*.ts', /* opts */ { eager: true });",
        "const g15 = import.meta.glob(/* pattern */ './mods/*.ts');",
        // --- exports ---
        "export * from './m';",
        "export * as ns from './m';",
        "export { a, b } from './m';",
        "export { a as b } from './m';",
        "export { a, b as c };",
        "export {};",
        "export type { T } from './t';",
        "export type { T };",
        "export default 42;",
        "export default function hello() {}",
        "export default class Widget {}",
        "export default function (x, y) { return x + y; }",
        // `export default` callable forms: both extractors compute
        // `bound_positional_params` for the default export (the #7618 arity lever
        // applied to the default form) — a bare arrow, and a bare identifier
        // resolved to a module-local `const`/`function`. Both paths must agree.
        "export default (x) => x;",
        "const single = (v) => !!v;\nexport default single;",
        "const dual = (a, b) => a + b;\nexport default dual;",
        "function guard(v) { return !!v; }\nexport default guard;",
        // `export default <ident>`: a bare identifier re-exporting an existing
        // named binding makes the default the same value as that binding, so both
        // extractors capture the identifier as `local_name` — the bare-identifier
        // spelling of `export { X as default }` (#7841). A non-identifier default
        // (here a call expression) introduces a fresh default and keeps
        // `local_name: None`. Both paths must agree.
        "export const i18n = createI18n();\nexport default i18n;",
        "export default createI18n();",
        "export function fn(a, b, c) { return a; }",
        "export function* gen(x) { yield x; }",
        "export async function afn(p, q) { return p; }",
        "export function destructured({ a, b }, [c], ...rest) { return a; }",
        "export class Klass {}",
        "export abstract class AbstractK {}",
        // a class method named `removeChild` / `appendChild` records the matching
        // DOM tree-mutation method in `dom_tree_methods` on both extractors
        // (custom tree type — `prefer-dom-node-remove` / `prefer-dom-node-append`
        // must not fire)
        "export class Node { removeChild(c) { this.children.splice(0, 1); } }",
        "export class Node { appendChild(c) { this.children.push(c); return c; } }",
        "export const single = 1;",
        "export const a1 = 1, b1 = 2, c1 = 3;",
        "export let mutable = 0;",
        "export var legacy = 0;",
        // `is_string_literal_const`: a `const` bound to a string literal or a
        // substitution-free template is a string-literal const; a `${}` slot, a
        // `let`/`var` binding, and non-string literals are not. Both extractors
        // must agree.
        "export const strConst = \"usd\";",
        "export const tplConst = `usd`;",
        "export const tplSlot = `a${x}`;",
        "export let strLet = \"x\";",
        // BigInt has a distinct oxc node but no tree-sitter `bigint` kind; both
        // extractors must agree it is NOT a primitive-literal export.
        "export const big = 123n;",
        "declare const obj: any; export const { signIn, signOut } = obj;",
        "declare const obj: any; export const { foo: bar } = obj;",
        "declare const obj: any; export const { a = 1, b } = obj;",
        "declare const arr: any; export const [first, second, ...others] = arr;",
        "declare const obj: any; export const { a: { b }, ...rest } = obj;",
        "declare const obj: any; export const [, skipped, { nested }] = obj;",
        "export type Alias = number;",
        "export interface Iface { x: number; }",
        "export enum Color { Red, Green }",
        // ambient `export declare …` — body-less but real named exports
        "export declare function ambientFn(name: string): void;",
        "export declare const ambientConst: number;",
        "export declare let ambientLet: number;",
        "export declare var ambientVar: number;",
        "export declare class AmbientClass {}",
        "export declare enum AmbientEnum { A, B }",
        "export declare namespace AmbientNs { const x: number; }",
        // namespace-scoped members are reachable only as `Ns.X`, never as a
        // module-level binding: both extractors record only the namespace name,
        // not its nested `export interface` / `export const` members. Two sibling
        // namespaces may each export an `X` without a module-level duplicate.
        "export namespace Ns { export interface X { a: number; } export const y = 1; }",
        "export namespace Outer { export interface X { a: number; }\n\
         export namespace Inner { export interface X { b: number; } } }",
        // overload signatures: body-less + implementation must yield ONE export
        "export function overloaded(a: string): void;\n\
         export function overloaded(a: number): void;\n\
         export function overloaded(a: any): void {}",
        // --- calls / new ---
        "f(a, b);",
        "f(a, obj.x, 42, ...spread);",
        "new Widget(config, handler);",
        "new Foo();",
        "ns.method(a);",
        "obj.prop.deep(x);",
        "f(g(h(a)), b);",
        "new Outer(new Inner(a));",
        "const c = compute(input);",
        // --- multi-byte / accents: offsets & columns must stay byte-based ---
        "const café = 1;\nimport { naïve } from './accentué';\nrender(café, naïve);",
        "// commentaire éàü\nnew Composé(arg);\nexport const ñ = 1;",
        "import { x } from './m';\n\n\nf(x);\nnew Y(z);",
        // 4-byte chars (emoji) inside strings before a call — byte offsets and
        // columns must stay byte-based, not char-based.
        "const s = '🚀🚀🚀'; launch(s, payload);\nnew Rocket(s);",
        "render('😀'); new Widget('x', '😀');",
        // --- a realistic mixed module ---
        "import React, { useState as useS, type FC } from 'react';\n\
         import * as utils from './utils';\n\
         import './styles.css';\n\
         export { helper } from './helpers';\n\
         export * from './all';\n\
         export * as everything from './everything';\n\
         export const value = 1, { destructured } = obj;\n\
         export default function App(props, ref) {\n\
           const [s, setS] = useState(0);\n\
           render(props);\n\
           return new Component(s);\n\
         }\n",
    ];

    #[test]
    fn oxc_matches_treesitter() {
        // Run every case under both grammars: `.tsx` (TSX) and `.ts`
        // (TypeScript). None of the cases use JSX, so both must agree, and the
        // oxc `SourceType` is selected from the path extension exactly as in
        // production (`source_type_for_path`).
        let variants: &[(Language, &str)] = &[
            (Language::Tsx, "diff.tsx"),
            (Language::TypeScript, "diff.ts"),
        ];
        for (lang, file) in variants {
            let path = Path::new(file);
            for (i, src) in DIFF_CASES.iter().enumerate() {
                let ts = extract_ts_treesitter(src, *lang);
                let mut oxc = extract_ts_oxc(src, path).expect("oxc extract");
                // `is_runtime_value` is a semantic enrichment only the oxc path
                // computes (it needs scope/reference analysis); the tree-sitter
                // path leaves it at the conservative `true`. Normalize it before
                // the syntactic-equivalence comparison so the differential test
                // keeps checking what tree-sitter can express.
                for imp in &mut oxc.imports {
                    imp.is_runtime_value = true;
                }
                // `callable_member_bounds` is likewise oxc-only: resolving a
                // factory object's members through the module's type
                // declarations needs the semantic model. The tree-sitter path
                // leaves it empty (the conservative "unknown arity"), so clear
                // it before the syntactic-equivalence comparison.
                for export in &mut oxc.exports {
                    export.callable_member_bounds.clear();
                }
                assert_eq!(
                    oxc, ts,
                    "case #{i} ({file}) diverged:\n--- source ---\n{src}\n\
                     --- oxc ---\n{oxc:#?}\n--- tree-sitter ---\n{ts:#?}"
                );
            }
        }
    }

    #[test]
    fn oxc_extracts_module_augmentation_members() {
        // `declare module '<spec>' { … }` captures the specifier and every
        // member the block adds to the augmented module — both `export`-prefixed
        // and bare declarations merge into the target's namespace. The block's
        // members are not recorded as the declaring file's own exports.
        let src = "declare module \"../glTFFileLoader\" {\n\
                   \x20   type MaterialVariantsController = { variants: string[] };\n\
                   \x20   export interface Extra { id: string }\n\
                   \x20   export const helper = 1;\n\
                   }\n\
                   export const local = 2;\n";
        let extract = extract_ts_oxc(src, Path::new("aug.ts")).expect("oxc extract");
        assert_eq!(extract.module_augmentations.len(), 1);
        let aug = &extract.module_augmentations[0];
        assert_eq!(aug.specifier, "../glTFFileLoader");
        let mut members = aug.members.clone();
        members.sort();
        assert_eq!(
            members,
            vec!["Extra", "MaterialVariantsController", "helper"]
        );
        // The augmentation block's members are not the file's own exports — only
        // the top-level `local` is.
        let own: Vec<&str> = extract.exports.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(own, vec!["local"]);
    }

    #[test]
    fn oxc_ignores_namespace_as_augmentation() {
        // A `namespace Foo { … }` is identifier-named, not a string-literal
        // module augmentation, so it produces no augmentation entry.
        let src = "export namespace Foo {\n\
                   \x20   export const bar = 1;\n\
                   }\n";
        let extract = extract_ts_oxc(src, Path::new("ns.ts")).expect("oxc extract");
        assert!(extract.module_augmentations.is_empty());
    }

    // #7706: the default export's `bound_positional_params` is computed from the
    // exported value, not hardcoded `None` — a bare identifier is resolved to
    // its module-local binding (the `export default notEmpty` idiom), while a
    // non-callable default carries no bound.
    #[test]
    fn oxc_computes_default_export_arity() {
        let bound = |src: &str| {
            let extract = extract_ts_oxc(src, Path::new("d.ts")).expect("oxc extract");
            let def = extract
                .exports
                .iter()
                .find(|e| e.kind == ExportKind::Default)
                .expect("default export");
            def.bound_positional_params
        };
        // `export default <single-arity>` — bare arrow, and identifiers resolved
        // to a module-local single-arity `const`/`function`.
        assert_eq!(bound("export default (x) => !!x;"), Some(1));
        assert_eq!(
            bound("const notEmpty = (v) => !!v;\nexport default notEmpty;"),
            Some(1)
        );
        assert_eq!(
            bound("function guard(v) { return !!v; }\nexport default guard;"),
            Some(1)
        );
        assert_eq!(
            bound("export default function only(x) { return x; }"),
            Some(1)
        );
        // A two-parameter default carries its own bound; `binds_at_most(1)` is
        // then false while `binds_at_most(2)` holds (`reduce`'s budget, #8137).
        assert_eq!(
            bound("const dual = (a, b) => a + b;\nexport default dual;"),
            Some(2)
        );
        assert_eq!(
            bound("export default function (a, b) { return a + b; }"),
            Some(2)
        );
        // A non-callable default has no statically-visible parameter list.
        assert_eq!(bound("export default 42;"), None);
        assert_eq!(bound("export default class Widget {}"), None);
    }

    // #6253: a factory object's members carry their own arity — from a
    // module-local declared type (even behind `Readonly<…>`, and even when the
    // initializer is an opaque `freeze(…)` call) or from a direct object literal.
    #[test]
    fn oxc_computes_export_callable_member_bounds() {
        let bounds = |src: &str, export_name: &str| {
            let extract = extract_ts_oxc(src, Path::new("f.ts")).expect("oxc extract");
            extract
                .exports
                .iter()
                .find(|e| e.name == export_name)
                .expect("export")
                .callable_member_bounds
                .clone()
        };
        assert_eq!(
            bounds(
                "type Factory = Readonly<{ create(column: string): string }>;\n\
                 export const Node: Factory = freeze<Factory>({ create(column) { return column; } });",
                "Node"
            ),
            vec![("create".to_string(), 1)]
        );
        assert_eq!(
            bounds(
                "export const Node = { create(column: string) { return column; }, of: (a: string, b: string) => a + b };",
                "Node"
            ),
            vec![("create".to_string(), 1), ("of".to_string(), 2)]
        );
        // An opaque initializer with no declared type exposes no member.
        assert!(bounds("export const Node = buildFactory();", "Node").is_empty());
        // A non-callable member carries no parameter list.
        assert!(bounds("export const Node = { kind: 'x' };", "Node").is_empty());
    }

    #[test]
    fn probe_path_asset_extension_does_not_stem_substitute_ts() {
        // Regression for #7410: `./index.less` next to an existing `index.ts`
        // must not stem-substitute the stylesheet extension for `.ts` and
        // resolve to the script sibling. A non-script asset extension resolves
        // to no module.
        let mut known = FxHashSet::default();
        known.insert(PathBuf::from("/proj/comp/index.ts"));
        assert_eq!(probe_path(Path::new("/proj/comp/index.less"), &known), None,);
        // Same for an image asset with a script sibling of the same stem.
        let mut known = FxHashSet::default();
        known.insert(PathBuf::from("/proj/assets/logo.ts"));
        assert_eq!(probe_path(Path::new("/proj/assets/logo.svg"), &known), None);
    }

    #[test]
    fn probe_path_extensionless_still_resolves_via_fallback() {
        // An extensionless specifier keeps resolving to its TS sibling.
        let mut known = FxHashSet::default();
        known.insert(PathBuf::from("/proj/foo.ts"));
        assert_eq!(
            probe_path(Path::new("/proj/foo"), &known),
            Some(PathBuf::from("/proj/foo.ts")),
        );
    }

    #[test]
    fn probe_path_vue_sfc_extension_resolves() {
        // `.vue` is a real script/SFC extension, resolved exactly.
        let mut known = FxHashSet::default();
        known.insert(PathBuf::from("/proj/comp.vue"));
        assert_eq!(
            probe_path(Path::new("/proj/comp.vue"), &known),
            Some(PathBuf::from("/proj/comp.vue")),
        );
    }

    #[test]
    fn probe_path_synthetic_pseudo_extension_preserved() {
        // A synthetic pseudo-extension that is part of the filename
        // (`cabinets_.$cabinetId`, TanStack Router) is not a real file-type
        // suffix: the TS extension is appended to the full path, not
        // substituted.
        let mut known = FxHashSet::default();
        known.insert(PathBuf::from("/proj/routes/cabinets_.$cabinetId.tsx"));
        assert_eq!(
            probe_path(Path::new("/proj/routes/cabinets_.$cabinetId"), &known),
            Some(PathBuf::from("/proj/routes/cabinets_.$cabinetId.tsx")),
        );
    }

    #[test]
    fn stylesheet_side_effect_import_forms_no_cycle() {
        // Regression for #7410: the standard component layout — `<comp>/index.ts`
        // imports the SFC, the SFC side-effect-imports `./index.less` — must not
        // fabricate a `SFC → index.ts` edge and report a cycle.
        let (_dir, index, paths) = build_index(&[
            (
                "popper/index.ts",
                "import Component from \"./popper.vue\";\nexport default Component;\n",
            ),
            (
                "popper/popper.vue",
                "<script setup lang=\"ts\">\nimport \"./index.less\";\n</script>\n<template><div/></template>\n",
            ),
        ]);
        let index_ts = &paths[0];
        let popper_vue = &paths[1];
        assert!(
            index.cycle_for(index_ts).is_none(),
            "index.ts must not be reported in a cycle"
        );
        assert!(
            index.cycle_for(popper_vue).is_none(),
            "popper.vue must not be reported in a cycle"
        );
        let less_import = index
            .get_imports(popper_vue)
            .iter()
            .find(|i| i.specifier == "./index.less")
            .expect("the `./index.less` side-effect import must be indexed");
        assert_eq!(
            less_import.source_path, None,
            "a stylesheet import must not resolve to a script sibling"
        );
    }

    #[test]
    fn genuine_value_import_cycle_still_flagged() {
        // A real `a.ts → b.ts → a.ts` runtime-value cycle is still reported.
        let (_dir, index, paths) = build_index(&[
            ("a.ts", "import B from \"./b\";\nexport const A = B;\n"),
            ("b.ts", "import A from \"./a\";\nexport const B = A;\n"),
        ]);
        assert!(
            index.cycle_for(&paths[0]).is_some(),
            "a genuine value-import cycle must still be flagged"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bare_specifier_through_node_modules_symlink_resolves_to_indexed_source_issue_8723() {
        let dir = TempDir::new().unwrap();
        let pkg = dir.path().join("packages/real");
        fs::create_dir_all(pkg.join("src")).unwrap();
        fs::write(
            pkg.join("package.json"),
            r#"{"name": "linked", "main": "src/index.ts"}"#,
        )
        .unwrap();
        fs::write(pkg.join("src/index.ts"), "export const x = 1;").unwrap();
        fs::create_dir_all(dir.path().join("node_modules")).unwrap();
        std::os::unix::fs::symlink(&pkg, dir.path().join("node_modules/linked")).unwrap();
        fs::create_dir_all(dir.path().join("app")).unwrap();
        fs::write(dir.path().join("app/a.ts"), "import { x } from 'linked';").unwrap();

        let importer = SourceFile {
            path: dir.path().join("app/a.ts"),
            language: Language::Tsx,
        };
        let target = SourceFile {
            path: pkg.join("src/index.ts"),
            language: Language::Tsx,
        };
        let index = ImportIndex::build(&[&importer, &target]);

        let imports = index.get_imports(&index.canonical(&importer.path));
        let resolved = imports.iter().find(|i| i.local_name == "x").unwrap();
        assert_eq!(
            resolved.source_path.as_ref(),
            Some(&std::fs::canonicalize(&target.path).unwrap()),
        );
    }
}
