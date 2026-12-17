//! Cross-file named-function duplicate detection.
//!
//! Bodies compare as tokens, ignoring comments and whitespace.
//! Bound names (own name, parameters, locals) compare by first-use rank.
//! Free names, literals and types compare as written.

use rustc_hash::{FxHashMap, FxHashSet};

use serde::{Deserialize, Serialize};
use tree_sitter::Node;

use crate::config::Config;
use crate::cross_file_cache::{CacheDir, Consumer, Detector, FileVisit, PerFile};
use crate::diagnostic::{Diagnostic, Severity};
use crate::files::{Language, SourceFile};
use crate::parsing::SharedParse;
use crate::project::import_index::collect_pattern_names;

pub const RULE_ID: &str = "no-duplicate-function";

fn is_target_language(lang: Language) -> bool {
    matches!(
        lang,
        Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Rust
    )
}

fn is_comment_kind(kind: &str) -> bool {
    matches!(kind, "comment" | "line_comment" | "block_comment")
}

/// Whether two files sit under distinct known manifest directories.
/// No manifest, or a shared one, means one package.
fn are_different_packages(a: Option<&std::path::Path>, b: Option<&std::path::Path>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a != b)
}

/// Whether a body name imports a different module per file.
/// Free names match within a bucket; one side suffices.
/// A renamed local can only exempt wrongly.
fn any_divergent_import_source(
    a: &FnEntry,
    b: &FnEntry,
    import_maps: &[FxHashMap<String, String>],
) -> bool {
    let map_a = &import_maps[a.file_idx];
    let map_b = &import_maps[b.file_idx];
    a.body_idents
        .iter()
        .any(|name| matches!((map_a.get(name), map_b.get(name)), (Some(sa), Some(sb)) if sa != sb))
}

/// Whether a specifier resolves inside the importing package or crate.
fn is_relative_specifier(spec: Option<&String>) -> bool {
    spec.is_some_and(|s| {
        s.starts_with('.')
            || s.starts_with("crate::")
            || s.starts_with("self::")
            || s.starts_with("super::")
    })
}

/// Whether either body name imports a relative module specifier.
/// A relative path resolves per package, so targets differ.
/// Free names match within a bucket; one side suffices.
fn any_relative_import_dependency(
    a: &FnEntry,
    b: &FnEntry,
    import_maps: &[FxHashMap<String, String>],
) -> bool {
    let map_a = &import_maps[a.file_idx];
    let map_b = &import_maps[b.file_idx];
    a.body_idents.iter().any(|name| {
        is_relative_specifier(map_a.get(name)) || is_relative_specifier(map_b.get(name))
    })
}

/// Whether a body name resolves to diverging module-local declarations.
/// The own name is skipped: export status varies.
/// Free names match within a bucket; one side suffices.
fn any_divergent_module_local(
    a: &FnEntry,
    b: &FnEntry,
    module_local_decls: &[FxHashMap<String, Vec<u8>>],
) -> bool {
    let locals_a = &module_local_decls[a.file_idx];
    let locals_b = &module_local_decls[b.file_idx];
    a.body_idents
        .iter()
        .filter(|name| name.as_str() != a.name)
        .any(|name| match (locals_a.get(name), locals_b.get(name)) {
            (Some(fa), Some(fb)) => fa != fb,
            (Some(_), None) | (None, Some(_)) => true,
            (None, None) => false,
        })
}

/// Whether the declaration at `decl` is `export`ed: a TS/JS `export` keyword
/// wraps the declaration in an `export_statement` ancestor. Walks up because a
/// `const` binding sits two levels under the `export_statement` (via its
/// `lexical_declaration`). A detached re-export (`export { foo }`) reads as
/// private here; the cross-package exemption then errs toward exempting, never
/// toward a missed duplicate.
fn is_exported(decl: Node) -> bool {
    let mut cur = decl.parent();
    while let Some(node) = cur {
        match node.kind() {
            "export_statement" => return true,
            "lexical_declaration" | "variable_declaration" => cur = node.parent(),
            _ => return false,
        }
    }
    false
}

/// Whether `kind` is a function-like scope — a node that introduces its own
/// binding scope and body. A declaration whose ancestor chain contains one of
/// these is nested inside another function rather than sitting at module level.
fn is_function_scope_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function_declaration"
            | "function_expression"
            | "arrow_function"
            | "generator_function"
            | "generator_function_declaration"
            | "method_definition"
    )
}

/// Whether any body free variable resolves to neither an import nor a top-level
/// module-local declaration — meaning it is bound in an enclosing function scope
/// (a closure capture). Applied only to nested functions: for a module-level
/// function every such free var is a global, which does not affect hoistability.
/// The function's own name is excluded (a nested recursive call is not a
/// capture). `body_idents` already excludes the function's own parameters.
fn has_enclosing_scope_capture(
    entry: &FnEntry,
    import_map: &FxHashMap<String, String>,
    module_local_decls: &FxHashMap<String, Vec<u8>>,
) -> bool {
    entry.body_idents.iter().any(|name| {
        name != &entry.name
            && !import_map.contains_key(name)
            && !module_local_decls.contains_key(name)
    })
}

/// A named function eligible to be compared against others.
#[derive(Clone, Serialize, Deserialize)]
struct FnEntry {
    /// Set by `lint_files` from the file order, never cached.
    #[serde(skip)]
    file_idx: usize,
    name: String,
    line: usize,
    column: usize,
    span: (usize, usize),
    /// Whether the declaration is `export`ed. A file-private (unexported) helper
    /// has no importable surface, so the "extract to a shared module" remedy does
    /// not apply across a package boundary.
    is_exported: bool,
    /// Exact token fingerprint of the head and body.
    signature: Vec<u8>,
    /// `signature` with bound names as first-use ranks; the bucket key.
    renamed_signature: Vec<u8>,
    /// Identifier names referenced in the body that are not the function's own
    /// parameters — an over-approximation of its free variables. Compared against
    /// each file's import map so a same-named alias resolving to a different
    /// module specifier per file is not treated as the same call.
    body_idents: FxHashSet<String>,
}

/// Catalog entry only; `main.rs` runs the detector itself.
pub fn register() -> crate::rules::RuleDef {
    crate::rules::RuleDef {
        meta: crate::rules::meta::RuleMeta {
            id: RULE_ID,
            description: "A named function must not be copied into another file, verbatim or with renamed parameters, locals or name.",
            remediation: "Extract the function into a shared module and import it from both call sites.",
            severity: Severity::Error,
            doc_url: None,
            categories: &["code-quality"],
            skip_in_test_dir: false,
            skip_in_relaxed_dir: false,
        },
        backends: vec![],
    }
}

/// The duplicate-function pass, fed by `cross_file_cache::prepass`.
pub struct Pass<'f> {
    per_file: PerFile<'f, FileExtraction>,
    reference_count: usize,
    min_body_tokens: usize,
}

impl<'f> Detector<'f> for Pass<'f> {
    fn new(
        files: &[&'f SourceFile],
        reference: &[&'f SourceFile],
        config: &Config,
        cache_dir: Option<&CacheDir>,
    ) -> Self {
        // Sample/example/docs/fixture/fuzz-harness dirs hold intentionally
        // self-contained, duplicated code; generated files are machine-emitted. Drop
        // both so a relaxed file is neither reported nor used as a canonical match.
        let is_checked = |f: &&SourceFile| {
            is_target_language(f.language)
                && !crate::rules::file_ctx::scan_path(&f.path).is_relaxed_dir
                && !crate::rules::file_ctx::is_generated_path(&f.path)
        };
        let mut checked: Vec<&SourceFile> = reference.iter().copied().filter(is_checked).collect();
        let reference_count = checked.len();
        checked.extend(files.iter().copied().filter(is_checked));
        // Below two files there is nothing to compare: extract nothing.
        if checked.len() < 2 {
            checked.clear();
        }

        // Cross-language rule: its single knob lives in a non-per-language
        // `[rules.<id>]` block, so the `Language` passed to the lookup is immaterial.
        let min_body_tokens = config.threshold(RULE_ID, "min_body_tokens", Language::TypeScript);
        Self {
            per_file: PerFile::new(checked, cache_dir, RULE_ID, min_body_tokens),
            reference_count,
            min_body_tokens,
        }
    }

    fn finish(self) -> Vec<Diagnostic> {
        let reference_count = self.reference_count;
        let files: Vec<&SourceFile> = self.per_file.files().to_vec();
        if files.len() < 2 {
            return vec![];
        }
        report(&files, reference_count, self.per_file.finish())
    }
}

impl Consumer for Pass<'_> {
    fn files(&self) -> &[&SourceFile] {
        self.per_file.files()
    }

    fn visit(&self, pos: usize, file: &mut FileVisit<'_>) {
        self.per_file.visit(pos, file, |file, shared| {
            extract_functions(file, shared, self.min_body_tokens)
        });
    }
}

fn report(
    files: &[&SourceFile],
    reference_count: usize,
    per_file: Vec<(std::sync::Arc<str>, FileExtraction)>,
) -> Vec<Diagnostic> {
    // Nearest crate or package manifest, one walk-up per file.
    // This runs beside `ProjectCtx::load`: no cached accessor.
    let package_dirs: Vec<Option<std::path::PathBuf>> = files
        .iter()
        .map(|f| {
            let manifest = if f.language == Language::Rust {
                "Cargo.toml"
            } else {
                "package.json"
            };
            f.path
                .parent()
                .and_then(|dir| crate::project::walk_up_finding(dir, manifest))
        })
        .collect();

    // Each file yields its functions, its import map (local-name →
    // module-specifier), and its module-local declarations (top-level
    // non-exported name → signature fingerprint). `collect` preserves file
    // order, so `import_maps[idx]` and `module_local_decls[idx]` belong to the
    // file whose functions carry `file_idx == idx`.
    let mut entries: Vec<FnEntry> = Vec::new();
    let mut import_maps: Vec<FxHashMap<String, String>> = Vec::with_capacity(per_file.len());
    let mut module_local_decls: Vec<FxHashMap<String, Vec<u8>>> =
        Vec::with_capacity(per_file.len());
    for (file_idx, (_, (file_entries, imports, locals))) in per_file.into_iter().enumerate() {
        entries.extend(
            file_entries
                .into_iter()
                .map(|entry| FnEntry { file_idx, ..entry }),
        );
        import_maps.push(imports);
        module_local_decls.push(locals);
    }

    let mut buckets: FxHashMap<&[u8], Vec<usize>> = FxHashMap::default();
    for (i, entry) in entries.iter().enumerate() {
        buckets
            .entry(entry.renamed_signature.as_slice())
            .or_default()
            .push(i);
    }

    let mut diags = Vec::new();
    for members in buckets.values() {
        if members.len() < 2 {
            continue;
        }
        // Inter-file only, in path then line order.
        // Reference files sort first, so the scanned copy reports.
        let mut ordered = members.clone();
        ordered.sort_by(|&a, &b| {
            let (ea, eb) = (&entries[a], &entries[b]);
            (ea.file_idx >= reference_count)
                .cmp(&(eb.file_idx >= reference_count))
                .then(files[ea.file_idx].path.cmp(&files[eb.file_idx].path))
                .then(ea.line.cmp(&eb.line))
        });
        // An exact copy reports against its first twin.
        // Any other copy reports against the first member.
        // One diagnostic per file and twin.
        let mut seen: FxHashSet<(usize, Option<usize>)> = FxHashSet::default();
        let mut pairs = Vec::new();
        for &i in &ordered {
            let entry = &entries[i];
            let twin = ordered
                .iter()
                .copied()
                .find(|&j| entries[j].name == entry.name && entries[j].signature == entry.signature)
                .filter(|&j| entries[j].file_idx != entry.file_idx);
            let canonical = twin.unwrap_or(ordered[0]);
            if entries[canonical].file_idx != entry.file_idx && seen.insert((entry.file_idx, twin))
            {
                pairs.push((i, canonical));
            }
        }

        for (m, c) in pairs {
            let entry = &entries[m];
            let canonical = &entries[c];
            // Two executable test specs may carry the same named helper
            // (`uniqueName`, a per-spec render setup) without it being a smell:
            // specs are meant to stand alone, so extracting shared state into a
            // common module would couple them. Mirrors the clone detector's
            // test-spec-sibling exemption. A duplicate involving shared test
            // infrastructure (`test-helpers/`, `__mocks__/`) is still reported —
            // there extraction is the right fix.
            if crate::clone_detection::are_test_spec_siblings(
                &files[entry.file_idx].path,
                &files[canonical.file_idx].path,
            ) {
                continue;
            }
            // A file-private helper copied into a *different* npm package
            // (different nearest `package.json`) is often deliberate: extracting
            // it into a shared package would either expose an internal helper as
            // public API or create a dependency cycle the packages avoid by
            // staying self-contained. With no importable surface, "extract and
            // import" is not actionable. Exported duplicates still flag — there
            // hoisting to a shared package is the right fix — and same-package
            // private duplicates still flag, where a local import is trivial.
            let is_rust = |e: &FnEntry| files[e.file_idx].language == Language::Rust;
            // A private Rust helper stays hoistable into a shared crate.
            let has_rust = is_rust(entry) || is_rust(canonical);
            let is_private_js_pair = !entry.is_exported && !canonical.is_exported && !has_rust;
            if is_private_js_pair
                && are_different_packages(
                    package_dirs[entry.file_idx].as_deref(),
                    package_dirs[canonical.file_idx].as_deref(),
                )
            {
                continue;
            }
            // Platform/runtime entry files (h3's `_entries/{bun,node,deno}.ts`)
            // carry byte-identical bodies that call a same-named local alias
            // resolving to a different runtime package per file — `import { serve
            // as srvxServe } from "srvx/bun"` vs `"srvx/node"`. The platform is
            // encoded in the import path, not a parameter, so the bodies cannot be
            // hoisted into one shared module: they are not interchangeable. Skip
            // when a body identifier resolves to imports with diverging module
            // specifiers across the two files.
            if any_divergent_import_source(entry, canonical, &import_maps) {
                continue;
            }
            // Driver adapters (`@prisma/adapter-neon`,
            // `@prisma/adapter-better-sqlite3`) each export a byte-identical
            // `convertDriverError` whose body delegates to a module-LOCAL
            // `mapDriverError`/`isDriverError` — a top-level non-exported
            // declaration defined differently per file (PostgreSQL vs SQLite error
            // mapping). The shared name resolves to a different implementation in
            // each file, so the bodies cannot be hoisted into one shared module:
            // the callee would rebind to the shared version and silently break each
            // adapter. Skip when a body identifier resolves to a module-local
            // declaration whose implementation diverges across the two files. A
            // body delegating only to imported, built-in, or byte-identical
            // module-local symbols carries no such divergence and stays flagged —
            // it is genuinely hoistable.
            if any_divergent_module_local(entry, canonical, &module_local_decls) {
                continue;
            }
            // Framework-adapter packages (`@xstate/svelte`, `@xstate/solid`,
            // `@xstate/vue`) each export the same thin public hook (`useMachine`,
            // `useStore`, `useAtomState`) whose byte-identical body delegates to a
            // package-LOCAL `useActor` imported via a relative specifier
            // (`./useActor`). A relative specifier resolves to a different file in
            // each package — its specifier text being identical does not make the
            // targets identical — so the bodies cannot be hoisted into one shared
            // module: each depends on its own framework-specific implementation.
            // Skip when the two functions live in different packages and a body
            // identifier resolves to a relative import in either file. A pure
            // cross-package duplicate with no relative-import delegation (e.g.
            // `shallowEqual`) stays flagged — it is genuinely hoistable.
            if are_different_packages(
                package_dirs[entry.file_idx].as_deref(),
                package_dirs[canonical.file_idx].as_deref(),
            ) && any_relative_import_dependency(entry, canonical, &import_maps)
            {
                continue;
            }
            let is_exact = entry.name == canonical.name && entry.signature == canonical.signature;
            let message = if is_exact {
                format!(
                    "Duplicate function `{}` — an identical definition is in `{}` at line {}. \
                     Extract it into a shared module and import it from both call sites.",
                    entry.name,
                    files[canonical.file_idx].path.display(),
                    canonical.line,
                )
            } else {
                format!(
                    "Function `{}` is a renamed copy of `{}` in `{}` at line {}. \
                     Extract it into a shared module and import it from both call sites.",
                    entry.name,
                    canonical.name,
                    files[canonical.file_idx].path.display(),
                    canonical.line,
                )
            };
            diags.push(Diagnostic {
                path: std::sync::Arc::from(files[entry.file_idx].path.as_path()),
                line: entry.line,
                column: entry.column,
                rule_id: RULE_ID.into(),
                message,
                severity: Severity::Error,
                span: Some(entry.span),
            });
        }
    }

    diags.sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));
    diags
}

/// A file's functions, import map and module-local declaration fingerprints.
type FileExtraction = (
    Vec<FnEntry>,
    FxHashMap<String, String>,
    FxHashMap<String, Vec<u8>>,
);

fn extract_functions(
    file: &SourceFile,
    shared: &mut SharedParse<'_>,
    min_body_tokens: usize,
) -> FileExtraction {
    let source = shared.source();
    // Minified/bundled files (e.g. `*-min.js`, `*.min.js`, webpack bundles, or a
    // multi-KB single payload line) are machine-emitted build artifacts whose
    // inlined/copy-pasted helpers flood this pass. Skip them via the same
    // predicate the per-file engine uses, so cross-file detection stays scoped to
    // authored source. (Reads source here because the name marker alone misses
    // unmarked bundles that the content heuristic catches.)
    if crate::rules::file_ctx::is_generated_content(source)
        || crate::rules::file_ctx::scan_minified(&file.path, source)
    {
        return (Vec::new(), FxHashMap::default(), FxHashMap::default());
    }
    let Some(tree) = shared.tree() else {
        return (Vec::new(), FxHashMap::default(), FxHashMap::default());
    };
    let bytes = source.as_bytes();

    // `name → signature` of every `is_module_local` function.
    let mut module_local_decls: FxHashMap<String, Vec<u8>> = FxHashMap::default();
    // Each entry is paired with whether it is nested inside another function.
    let mut entries: Vec<(FnEntry, bool)> = Vec::new();
    let mut import_map = FxHashMap::default();
    if file.language == Language::Rust {
        // Inline `crate::`/`super::` paths read as crate-relative imports.
        import_map.insert("crate".to_string(), "crate::".to_string());
        import_map.insert("super".to_string(), "super::".to_string());
    }
    // Kinds of the current node's ancestors, root first, and how many of them
    // are function scopes: the nesting and module-level facts without `parent()`.
    let mut ancestors: Vec<&'static str> = Vec::new();
    let mut function_scopes = 0usize;
    let mut cursor = tree.walk();
    'walk: loop {
        let node = cursor.node();
        let kind = node.kind();
        if kind == "import_statement" {
            collect_import(node, bytes, &mut import_map);
        }
        if kind == "use_declaration"
            && let Some(argument) = node.child_by_field_name("argument")
        {
            collect_use(argument, "", bytes, &mut import_map);
        }
        if let Some((name, decl, sig_node, body)) = named_function_parts(node) {
            let scan = scan_function(sig_node, body, bytes);
            // Before the size gate: a tiny divergent callee still matters.
            if is_module_local(node, &ancestors)
                && let Ok(text) = name.utf8_text(bytes)
                && !text.is_empty()
            {
                module_local_decls.insert(text.to_string(), scan.signature.clone());
            }
            if let Some(entry) = finish_entry(name, decl, scan, bytes, min_body_tokens) {
                entries.push((entry, function_scopes > 0));
            }
        }
        if cursor.goto_first_child() {
            ancestors.push(kind);
            function_scopes += usize::from(is_function_scope_kind(kind));
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                break 'walk;
            }
            let left = ancestors.pop().unwrap_or_default();
            function_scopes -= usize::from(is_function_scope_kind(left));
        }
    }

    // A nested function that captures an enclosing-scope binding is not
    // hoistable: a body free variable that resolves to neither an import nor a
    // top-level module-local declaration is bound in an enclosing function scope
    // (a closure capture, like a `setup(props)` parameter or a `const`
    // destructured from a per-component call). Extracting such a function into a
    // shared module would require passing the capture as a parameter, changing
    // its signature, so it is not the cross-file duplicate this rule targets.
    // Drop it before any comparison. (A referenced JS global absent from both
    // maps also triggers this and is skipped — an acceptable, FP-safe miss,
    // confined to nested functions.) The import map is fully built here, so a
    // free var is checked against every import regardless of source order.
    let entries: Vec<FnEntry> = entries
        .into_iter()
        .filter(|(entry, is_nested)| {
            !(*is_nested && has_enclosing_scope_capture(entry, &import_map, &module_local_decls))
        })
        .map(|(entry, _)| entry)
        .collect();

    (entries, import_map, module_local_decls)
}

/// Whether the named function `node`, under `ancestors` (kinds, root first), is
/// a top-level, non-`export`ed declaration: a `function foo() {…}`, a
/// `const foo = (…) => {…}` / `const foo = function (…) {…}` binding (and the
/// `let`/`var` forms), or a Rust `fn` without `pub`. The same name can be a
/// different implementation per file, so a body delegating to one may not be
/// interchangeable across files. An `export`ed declaration sits under an
/// `export_statement`, one level deeper: it carries an importable surface, not
/// a hidden divergence.
fn is_module_local(node: Node, ancestors: &[&str]) -> bool {
    match (ancestors, node.kind()) {
        ([_], "function_declaration") => true,
        ([_], "function_item") => !node
            .named_children(&mut node.walk())
            .any(|c| c.kind() == "visibility_modifier"),
        ([_, parent], "variable_declarator") => {
            matches!(*parent, "lexical_declaration" | "variable_declaration")
        }
        _ => false,
    }
}

/// Record every local binding an `import` statement introduces as
/// `local-name → module-specifier`. Default (`import d from "m"`), namespace
/// (`import * as n from "m"`), and named (`import { a as b } from "m"`) clauses
/// are covered; for an aliased named import the *local* name (`b`) is the key.
fn collect_import(node: Node, source: &[u8], map: &mut FxHashMap<String, String>) {
    let Some(specifier) = import_specifier_text(node, source) else {
        return;
    };
    let Some(clause) = node
        .named_children(&mut node.walk())
        .find(|c| c.kind() == "import_clause")
    else {
        return;
    };
    let mut cursor = clause.walk();
    for child in clause.named_children(&mut cursor) {
        match child.kind() {
            "identifier" => insert_local(child, source, &specifier, map),
            "namespace_import" => {
                if let Some(id) = child
                    .named_children(&mut child.walk())
                    .find(|c| c.kind() == "identifier")
                {
                    insert_local(id, source, &specifier, map);
                }
            }
            "named_imports" => {
                let mut nested = child.walk();
                for spec in child.named_children(&mut nested) {
                    if spec.kind() != "import_specifier" {
                        continue;
                    }
                    // `{ a }` → local `a`; `{ a as b }` → local `b`. The local
                    // binding is the last identifier of the specifier.
                    if let Some(local) = spec
                        .named_children(&mut spec.walk())
                        .filter(|c| c.kind() == "identifier")
                        .last()
                    {
                        insert_local(local, source, &specifier, map);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Insert `local-name → specifier` for an identifier node, skipping empties.
fn insert_local(id: Node, source: &[u8], specifier: &str, map: &mut FxHashMap<String, String>) {
    if let Ok(name) = id.utf8_text(source)
        && !name.is_empty()
    {
        map.insert(name.to_string(), specifier.to_string());
    }
}

/// Record each name a Rust `use` binds, with its path.
fn collect_use(node: Node, prefix: &str, source: &[u8], map: &mut FxHashMap<String, String>) {
    let full_path = |path: Node| {
        let text = path.utf8_text(source).unwrap_or("");
        if prefix.is_empty() {
            text.to_string()
        } else {
            format!("{prefix}::{text}")
        }
    };
    match node.kind() {
        "identifier" | "scoped_identifier" => {
            let local = node.child_by_field_name("name").unwrap_or(node);
            insert_local(local, source, &full_path(node), map);
        }
        "use_as_clause" => {
            if let (Some(path), Some(alias)) = (
                node.child_by_field_name("path"),
                node.child_by_field_name("alias"),
            ) {
                insert_local(alias, source, &full_path(path), map);
            }
        }
        "scoped_use_list" => {
            let nested = node
                .child_by_field_name("path")
                .map_or_else(|| prefix.to_string(), full_path);
            if let Some(list) = node.child_by_field_name("list") {
                collect_use(list, &nested, source, map);
            }
        }
        "use_list" => {
            for child in node.named_children(&mut node.walk()) {
                collect_use(child, prefix, source, map);
            }
        }
        _ => {}
    }
}

/// The unquoted module specifier of an `import` statement — its `string` child.
fn import_specifier_text(node: Node, source: &[u8]) -> Option<String> {
    let str_node = node
        .named_children(&mut node.walk())
        .find(|c| c.kind() == "string")?;
    let raw = str_node.utf8_text(source).ok()?;
    Some(
        raw.trim_matches(|c| c == '\'' || c == '"' || c == '`')
            .to_string(),
    )
}

/// The `(name, declaration, signature node, body)` of a named function.
/// Forms: TS `function` declarations and `const` bindings, Rust `fn` items.
/// Bodiless forms are skipped.
fn named_function_parts<'a>(node: Node<'a>) -> Option<(Node<'a>, Node<'a>, Node<'a>, Node<'a>)> {
    match node.kind() {
        "function_declaration" | "function_item" => {
            let name = node.child_by_field_name("name")?;
            let body = node.child_by_field_name("body")?;
            Some((name, node, node, body))
        }
        "variable_declarator" => {
            let name = node.child_by_field_name("name")?;
            if name.kind() != "identifier" {
                return None;
            }
            let value = node.child_by_field_name("value")?;
            if !matches!(value.kind(), "arrow_function" | "function_expression") {
                return None;
            }
            let body = value.child_by_field_name("body")?;
            Some((name, node, value, body))
        }
        _ => None,
    }
}

/// One function, from one walk of its owner header, signature node and body:
/// the exact token fingerprint, where its `identifier` tokens sit (so the renamed
/// fingerprint is a rewrite, not a second walk), the names it binds and the
/// identifiers its parameters and body reference.
#[derive(Default)]
struct FnScan<'s> {
    signature: Vec<u8>,
    body_token_count: usize,
    /// `(offset in signature, text)` of every emitted UTF-8 `identifier` token.
    identifier_tokens: Vec<(usize, &'s str)>,
    bound_names: Vec<String>,
    param_idents: Vec<&'s str>,
    body_idents: Vec<&'s str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    /// The `impl`/`trait` header: tokens only.
    Owner,
    /// A signature child outside the fingerprint: binding names only.
    Unprinted,
    /// Type parameters and return type.
    Head,
    /// The parameter list: its identifiers are not free names of the body.
    Params,
    /// The body: its tokens count toward the size gate.
    Body,
}

fn scan_function<'s>(sig_node: Node, body: Node, source: &'s [u8]) -> FnScan<'s> {
    let mut scan = FnScan::default();
    let owner = sig_node
        .parent()
        .filter(|list| list.kind() == "declaration_list")
        .and_then(|list| list.parent())
        .filter(|owner| matches!(owner.kind(), "impl_item" | "trait_item"));
    let mut cursor = sig_node.walk();
    if let Some(owner) = owner {
        for child in owner.children(&mut cursor) {
            if child.kind() != "declaration_list" {
                scan_part(child, Part::Owner, source, &mut scan);
            }
        }
    }
    collect_binding(sig_node, source, &mut scan.bound_names);
    let fields = [
        sig_node.child_by_field_name("type_parameters"),
        sig_node.child_by_field_name("parameters"),
        sig_node.child_by_field_name("return_type"),
    ];
    if let Some(params) = fields[1] {
        collect_param_bindings(params, source, &mut scan.bound_names);
    }
    for (field, part) in fields.iter().zip([Part::Head, Part::Params, Part::Head]) {
        if let Some(head) = field {
            scan_part(*head, part, source, &mut scan);
        }
    }
    scan.signature.extend_from_slice(b"\x00body\x00");
    scan_part(body, Part::Body, source, &mut scan);
    // Signature children outside the fingerprint still bind names (a Rust
    // `fn(x: u32)` type in a `where` clause).
    cursor.reset(sig_node);
    for child in sig_node.named_children(&mut cursor) {
        let printed = child == body || fields.contains(&Some(child));
        if !printed {
            scan_part(child, Part::Unprinted, source, &mut scan);
        }
    }
    scan
}

/// One cursor walk of `root`. Every part but `Owner` collects binding names;
/// `Owner`/`Head`/`Params`/`Body` print tokens; `Params`/`Body` collect
/// identifiers. Tokens stop at an error or missing node, names do not.
fn scan_part<'s>(root: Node, part: Part, source: &'s [u8], scan: &mut FnScan<'s>) {
    let prints = part != Part::Unprinted;
    let binds = part != Part::Owner;
    let mut cursor = root.walk();
    let mut depth = 0usize;
    let mut silent_from: Option<usize> = None;
    'walk: loop {
        let node = cursor.node();
        let kind = node.kind();
        let is_broken = node.is_error() || node.is_missing();
        let is_printing = prints && silent_from.is_none();
        if is_printing && is_broken {
            silent_from = Some(depth);
        }
        record_identifier(node, kind, part, source, scan);
        if binds && node.is_named() {
            // `root` is the signature's own child: its field is the caller's.
            if depth > 0 && cursor.field_name() == Some("parameters") {
                collect_param_bindings(node, source, &mut scan.bound_names);
            }
            collect_binding(node, source, &mut scan.bound_names);
        }
        let has_child = cursor.goto_first_child();
        if !has_child && is_printing && !is_broken {
            print_token(node, kind, part, source, scan);
        }
        if has_child {
            depth += 1;
            continue;
        }
        loop {
            if silent_from == Some(depth) {
                silent_from = None;
            }
            if depth == 0 {
                break 'walk;
            }
            if cursor.goto_next_sibling() {
                break;
            }
            cursor.goto_parent();
            depth -= 1;
        }
    }
}

/// Record `node` as a parameter or body identifier when it is an `identifier`
/// or the root of a Rust `crate::`/`super::` path.
fn record_identifier<'s>(
    node: Node,
    kind: &str,
    part: Part,
    source: &'s [u8],
    scan: &mut FnScan<'s>,
) {
    let idents = match part {
        Part::Params => &mut scan.param_idents,
        Part::Body => &mut scan.body_idents,
        Part::Owner | Part::Unprinted | Part::Head => return,
    };
    let is_path_root = matches!(kind, "crate" | "super")
        && node
            .parent()
            .is_some_and(|p| matches!(p.kind(), "scoped_identifier" | "scoped_type_identifier"));
    if (kind == "identifier" || is_path_root)
        && let Some(bytes) = source.get(node.start_byte()..node.end_byte())
        && let Ok(text) = std::str::from_utf8(bytes)
        && !text.is_empty()
    {
        idents.push(text);
    }
}

fn print_token<'s>(node: Node, kind: &str, part: Part, source: &'s [u8], scan: &mut FnScan<'s>) {
    if is_comment_kind(kind) {
        return;
    }
    let Some(text) = source.get(node.start_byte()..node.end_byte()) else {
        return;
    };
    if text.is_empty() {
        return;
    }
    let sig = &mut scan.signature;
    sig.extend_from_slice(&node.kind_id().to_le_bytes());
    sig.push(0);
    if kind == "identifier"
        && let Ok(name) = std::str::from_utf8(text)
    {
        scan.identifier_tokens.push((sig.len(), name));
    }
    sig.extend_from_slice(text);
    sig.push(0);
    if part == Part::Body {
        scan.body_token_count += 1;
    }
}

/// The names a parameter list binds.
fn collect_param_bindings(params: Node, source: &[u8], out: &mut Vec<String>) {
    for param in params.named_children(&mut params.walk()) {
        let pattern = param.child_by_field_name("pattern").unwrap_or(param);
        collect_pattern_names(pattern, source, out);
    }
}

/// The name `node` itself binds, if it is a declarator or binding head.
fn collect_binding(node: Node, source: &[u8], out: &mut Vec<String>) {
    let binding = match node.kind() {
        "variable_declarator"
        | "function_declaration"
        | "function_item"
        | "function_expression"
        | "generator_function"
        | "generator_function_declaration" => node.child_by_field_name("name"),
        "arrow_function" | "catch_clause" => node.child_by_field_name("parameter"),
        "let_declaration" | "for_expression" => node.child_by_field_name("pattern"),
        "for_in_statement" if node.child_by_field_name("kind").is_some() => {
            node.child_by_field_name("left")
        }
        _ => None,
    };
    if let Some(binding) = binding {
        collect_pattern_names(binding, source, out);
    }
}

fn finish_entry(
    name: Node,
    decl: Node,
    scan: FnScan<'_>,
    source: &[u8],
    min_body_tokens: usize,
) -> Option<FnEntry> {
    if scan.body_token_count < min_body_tokens {
        return None;
    }
    let name_text = source.get(name.start_byte()..name.end_byte())?;
    let name_str = std::str::from_utf8(name_text).ok()?.to_string();
    let mut bound: FxHashSet<&str> = FxHashSet::default();
    bound.insert(&name_str);
    bound.extend(scan.bound_names.iter().map(String::as_str));
    let renamed_signature = rename_bound(&scan.signature, &scan.identifier_tokens, &bound);

    // Free-ish names: body identifiers minus the function's own parameters, so a
    // parameter named like an import is not mistaken for that import. A path
    // root in a parameter type binds nothing.
    let params_idents: FxHashSet<&str> = scan
        .param_idents
        .into_iter()
        .filter(|n| !matches!(*n, "crate" | "super"))
        .collect();
    let body_idents: FxHashSet<String> = scan
        .body_idents
        .into_iter()
        .filter(|n| !params_idents.contains(n))
        .map(str::to_string)
        .collect();

    let pos = name.start_position();
    Some(FnEntry {
        file_idx: 0,
        line: pos.row + 1,
        column: pos.column + 1,
        span: (decl.start_byte(), decl.end_byte() - decl.start_byte()),
        is_exported: is_exported(decl),
        renamed_signature,
        signature: scan.signature,
        body_idents,
        name: name_str,
    })
}

/// `signature` with each bound `identifier` token replaced by its first-use rank.
/// The bound set is complete before ranking, so a use before its declaration
/// (hoisting) ranks too.
fn rename_bound(signature: &[u8], tokens: &[(usize, &str)], bound: &FxHashSet<&str>) -> Vec<u8> {
    let mut out = Vec::with_capacity(signature.len());
    let mut seen: Vec<&str> = Vec::new();
    let mut copied = 0;
    for &(offset, text) in tokens {
        if !bound.contains(text) {
            continue;
        }
        let rank = seen.iter().position(|s| *s == text).unwrap_or(seen.len());
        if rank == seen.len() {
            seen.push(text);
        }
        out.extend_from_slice(&signature[copied..offset]);
        // Identifiers never start with 0x01, so ranks cannot collide.
        out.push(1);
        out.extend_from_slice(&rank.to_le_bytes());
        copied = offset + text.len();
    }
    out.extend_from_slice(&signature[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn write(dir: &tempfile::TempDir, name: &str, content: &str) -> SourceFile {
        let path = dir.path().join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, content).unwrap();
        let language = match path.extension().and_then(|e| e.to_str()) {
            Some("rs") => Language::Rust,
            Some("tsx") => Language::Tsx,
            Some("js") => Language::JavaScript,
            _ => Language::TypeScript,
        };
        SourceFile { path, language }
    }

    fn run(files: &[&SourceFile]) -> Vec<Diagnostic> {
        crate::cross_file_cache::lint_files::<Pass>(files, &[], &Config::default(), None)
    }

    /// Drop a `package.json` (so a file under it resolves to that package root)
    /// at `dir/rel/package.json` with the given npm `name`.
    fn write_pkg(dir: &tempfile::TempDir, rel: &str, name: &str) {
        let path = dir.path().join(rel).join("package.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("{{ \"name\": \"{name}\" }}")).unwrap();
    }

    // A file-private helper (unexported), mirroring tonal's `ascR`/`descR`.
    const PRIVATE_HELPER: &str = "\
function ascR(b: number, n: number): number[] {
  const a = [];
  for (; n--; a[n] = n + b);
  return a;
}
";

    // The exact copy-paste from saurenya MR 1292.
    const CELL_TO_STRING: &str = "\
function cellToString(cell: unknown): string {
  if (typeof cell === \"string\") return cell;
  if (typeof cell === \"number\" || typeof cell === \"boolean\") return String(cell);
  return \"\";
}
";

    #[test]
    fn flags_duplicate_named_function_across_files() {
        // Regression (saurenya MR 1292): `cellToString` pasted verbatim into two
        // import readers. ~30 body tokens — under no-clones' 100-token window.
        let dir = tempfile::tempdir().unwrap();
        let a = write(
            &dir,
            "direct-reader.ts",
            &format!("export const x = 1;\n{CELL_TO_STRING}"),
        );
        let b = write(
            &dir,
            "hipra.ts",
            &format!("export const y = 2;\n{CELL_TO_STRING}"),
        );
        let diags = run(&[&a, &b]);
        assert_eq!(diags.len(), 1, "the pasted function must be flagged");
        assert_eq!(diags[0].rule_id, RULE_ID);
        assert!(
            diags[0]
                .message
                .starts_with("Duplicate function `cellToString`")
        );
        // Canonical is the lexicographically-first path; hipra.ts reports it.
        assert!(diags[0].path.ends_with("hipra.ts"));
        assert!(diags[0].message.contains("direct-reader.ts"));
    }

    #[test]
    fn comment_inside_body_is_ignored() {
        // Whitespace and an extra comment inside one copy must not hide the dup.
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.ts", CELL_TO_STRING);
        let with_comment = "\
function cellToString(cell: unknown): string {
  // explain the primitive cases
  if (typeof cell === \"string\") return cell;
  if (typeof cell === \"number\" || typeof cell === \"boolean\")    return String(cell);
  return \"\";
}
";
        let b = write(&dir, "b.ts", with_comment);
        assert_eq!(
            run(&[&a, &b]).len(),
            1,
            "comments and whitespace are not part of the body"
        );
    }

    #[test]
    fn same_name_different_body_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.ts", CELL_TO_STRING);
        let variant = "\
function cellToString(cell: unknown): string {
  if (typeof cell === \"string\") return cell.trim();
  if (typeof cell === \"number\" || typeof cell === \"boolean\") return String(cell);
  if (cell == null) return \"n/a\";
  return \"\";
}
";
        let b = write(&dir, "b.ts", variant);
        assert!(
            run(&[&a, &b]).is_empty(),
            "a different body is not a duplicate"
        );
    }

    #[test]
    fn different_name_same_body_flagged_as_renamed_copy() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.ts", CELL_TO_STRING);
        let renamed = CELL_TO_STRING.replace("cellToString", "stringifyCell");
        let b = write(&dir, "b.ts", &renamed);
        let diags = run(&[&a, &b]);
        assert_eq!(diags.len(), 1, "a renamed function is still a copy");
        assert!(diags[0].path.ends_with("b.ts"));
        assert!(diags[0].message.contains("renamed copy of `cellToString`"));
    }

    #[test]
    fn renamed_copy_is_flagged_and_names_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let original = "\
export function cellToString(cell: unknown): string {
  const kind = typeof cell;
  if (kind === \"number\" || kind === \"boolean\") return String(cell);
  return \"\";
}
";
        let renamed = original
            .replace("cellToString", "stringifyCell")
            .replace("cell", "value")
            .replace("kind", "sort");
        let a = write(&dir, "a.ts", original);
        let b = write(&dir, "b.ts", &renamed);
        let diags = run(&[&a, &b]);
        assert_eq!(diags.len(), 1, "a copy with renamed bound names is flagged");
        assert!(diags[0].path.ends_with("b.ts"));
        assert!(diags[0].message.contains("renamed copy of `cellToString`"));
        assert!(diags[0].message.contains("a.ts"));
    }

    #[test]
    fn renamed_copy_calling_another_function_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let original = "\
export function cellToString(cell: unknown): string {
  const kind = typeof cell;
  if (kind === \"number\" || kind === \"boolean\") return String(cell);
  return \"\";
}
";
        let other = "\
export function cellToNumber(item: unknown): string {
  const sort = typeof item;
  if (sort === \"number\" || sort === \"boolean\") return Number(item);
  return \"\";
}
";
        let a = write(&dir, "a.ts", original);
        let b = write(&dir, "b.ts", other);
        assert!(run(&[&a, &b]).is_empty(), "another callee is not a copy");
    }

    #[test]
    fn renamed_copy_with_another_default_callee_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let original = "\
export function f(cb = handleA, value: number) {
  const total = value + 1;
  if (total > 10) return cb(total);
  return total;
}
";
        let other = "\
export function g(fn = handleB, amount: number) {
  const sum = amount + 1;
  if (sum > 10) return fn(sum);
  return sum;
}
";
        let a = write(&dir, "a.ts", original);
        let b = write(&dir, "b.ts", other);
        assert!(run(&[&a, &b]).is_empty(), "another default callee differs");
    }

    #[test]
    fn renamed_copy_with_another_literal_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let original = "\
export function cellToString(cell: unknown): string {
  const kind = typeof cell;
  if (kind === \"number\" || kind === \"boolean\") return String(cell);
  return \"\";
}
";
        let other = "\
export function stringifyCell(value: unknown): string {
  const sort = typeof value;
  if (sort === \"number\" || sort === \"bigint\") return String(value);
  return \"\";
}
";
        let a = write(&dir, "a.ts", original);
        let b = write(&dir, "b.ts", other);
        assert!(run(&[&a, &b]).is_empty(), "another literal is not a copy");
    }

    #[test]
    fn one_name_split_into_two_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let original = "\
export function cellToString(cell: unknown): string {
  const kind = typeof cell;
  if (kind === \"number\" || kind === \"boolean\") return String(cell);
  return kind;
}
";
        let other = "\
export function stringifyCell(value: unknown): string {
  const sort = typeof value;
  if (sort === \"number\" || sort === \"boolean\") return String(value);
  return value;
}
";
        let a = write(&dir, "a.ts", original);
        let b = write(&dir, "b.ts", other);
        assert!(run(&[&a, &b]).is_empty(), "one name became two names");
    }

    #[test]
    fn renamed_trivial_function_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.ts", "function a(x) { return x; }\n");
        let b = write(&dir, "b.ts", "function b(y) { return y; }\n");
        assert!(run(&[&a, &b]).is_empty(), "a trivial function is ignored");
    }

    #[test]
    fn trivial_function_below_threshold_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.ts", "export function noop() {}\n");
        let b = write(&dir, "b.ts", "export function noop() {}\n");
        assert!(
            run(&[&a, &b]).is_empty(),
            "a body under min_body_tokens is ignored"
        );
    }

    #[test]
    fn flags_duplicate_arrow_const() {
        let dir = tempfile::tempdir().unwrap();
        let arrow = CELL_TO_STRING
            .replace(
                "function cellToString(cell: unknown): string {",
                "const cellToString = (cell: unknown): string => {",
            )
            .replace("\n}\n", "\n};\n");
        let a = write(&dir, "a.ts", &arrow);
        let b = write(&dir, "b.ts", &arrow);
        let diags = run(&[&a, &b]);
        assert_eq!(
            diags.len(),
            1,
            "a duplicated arrow-const function is flagged"
        );
        assert!(diags[0].message.contains("`cellToString`"));
    }

    #[test]
    fn sibling_test_specs_not_flagged() {
        // Two executable specs may carry the same named helper without it being a
        // smell — specs stand alone. Mirrors the clone detector's exemption.
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.test.ts", CELL_TO_STRING);
        let b = write(&dir, "b.test.ts", CELL_TO_STRING);
        assert!(run(&[&a, &b]).is_empty(), "sibling test specs are exempt");
    }

    #[test]
    fn helper_duplicated_in_spec_is_flagged() {
        // Shared test infrastructure (`render.tsx`) is NOT a spec: a function
        // pasted from it into a spec should be imported, so it stays flagged.
        // (saurenya: `Wrapper` in `test-helpers/render.tsx` vs a `.test.tsx`.)
        let dir = tempfile::tempdir().unwrap();
        let helper = write(&dir, "render.tsx", CELL_TO_STRING);
        let spec = write(&dir, "feature.test.tsx", CELL_TO_STRING);
        let diags = run(&[&helper, &spec]);
        assert_eq!(
            diags.len(),
            1,
            "a helper duplicated into a spec is still flagged"
        );
        // Canonical is the lexicographically-first path (`feature.test.tsx`);
        // the helper reports it.
        assert!(diags[0].path.ends_with("render.tsx"));
    }

    #[test]
    fn formatting_insensitive() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.ts", CELL_TO_STRING);
        let reformatted = CELL_TO_STRING
            .replace("  ", "\t")
            .replace(") return", ")\n    return");
        let b = write(&dir, "b.ts", &reformatted);
        assert_eq!(
            run(&[&a, &b]).len(),
            1,
            "token-based match ignores formatting"
        );
    }

    #[test]
    fn overload_signatures_not_flagged() {
        // The bodiless overload signatures are skipped (no `body` field); only the
        // implementation has a body, and the two implementations differ.
        let dir = tempfile::tempdir().unwrap();
        let a = write(
            &dir,
            "a.ts",
            "function pick(x: number): number;\nfunction pick(x: string): string;\nfunction pick(x: unknown) { return x as number; }\n",
        );
        let b = write(
            &dir,
            "b.ts",
            "function pick(x: number): number;\nfunction pick(x: string): string;\nfunction pick(x: unknown) { return String(x); }\n",
        );
        assert!(
            run(&[&a, &b]).is_empty(),
            "overload signatures have no body and differ in impl"
        );
    }

    #[test]
    fn bucket_of_three_yields_two_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.ts", CELL_TO_STRING);
        let b = write(&dir, "b.ts", CELL_TO_STRING);
        let c = write(&dir, "c.ts", CELL_TO_STRING);
        let diags = run(&[&a, &b, &c]);
        assert_eq!(diags.len(), 2, "N files yield N-1 diagnostics");
        assert!(diags.iter().all(|d| d.message.contains("a.ts")));
        assert!(diags[0].path.ends_with("b.ts"));
        assert!(diags[1].path.ends_with("c.ts"));
    }

    #[test]
    fn same_name_same_body_different_param_type_not_flagged() {
        // Issue #4574 / recommended fix: two `toOption` map `{id,name}` to a
        // labelled option with byte-identical bodies but different parameter and
        // return types. Not interchangeable — different keys, no finding.
        let dir = tempfile::tempdir().unwrap();
        let a = write(
            &dir,
            "a.ts",
            "function toOption(e: ScopeEntity): Option {\n  return { value: e.id, label: e.name, extra: e.id };\n}\n",
        );
        let b = write(
            &dir,
            "b.ts",
            "function toOption(e: DataTableFilterEntity): MultipleSelectorOption {\n  return { value: e.id, label: e.name, extra: e.id };\n}\n",
        );
        assert!(
            run(&[&a, &b]).is_empty(),
            "different param/return types are not duplicates"
        );
    }

    #[test]
    fn same_name_same_body_different_arity_not_flagged() {
        // Issue #4574 shape 1: `wrap()` vs `wrap(queryClient)` — different arity,
        // same JSX-returning body shape. Distinct signatures, no finding.
        let dir = tempfile::tempdir().unwrap();
        let with_param = "\
function wrap(queryClient: QueryClient) {
  const factory = queryClient;
  return ({ children }: { children: ReactNode }) => factory;
}
";
        let no_param = "\
function wrap() {
  const factory = new QueryClient();
  return ({ children }: { children: ReactNode }) => factory;
}
";
        let a = write(&dir, "a.tsx", with_param);
        let b = write(&dir, "b.tsx", no_param);
        assert!(
            run(&[&a, &b]).is_empty(),
            "different arity functions are not duplicates"
        );
    }

    #[test]
    fn same_name_same_body_different_return_type_not_flagged() {
        // Issue #4574 shape 2 generalized: identical body and param name, but the
        // return-type annotation diverges. Distinct keys, no finding.
        let dir = tempfile::tempdir().unwrap();
        let a = write(
            &dir,
            "a.ts",
            "function load(id: string): Promise<User> {\n  const url = `/api/v1/users/${id}`;\n  return fetch(url).then((r) => r.json());\n}\n",
        );
        let b = write(
            &dir,
            "b.ts",
            "function load(id: string): Promise<Team> {\n  const url = `/api/v1/users/${id}`;\n  return fetch(url).then((r) => r.json());\n}\n",
        );
        assert!(
            run(&[&a, &b]).is_empty(),
            "different return-type annotations are not duplicates"
        );
    }

    #[test]
    fn same_name_same_body_different_generic_constraints_not_flagged() {
        // Issue #6827 (drizzle-orm): two dialect-specific `alias` functions with
        // byte-identical bodies, parameters, and return types but divergent
        // generic constraints (`TTable extends SQLiteTable | SQLiteViewBase` vs
        // `TTable extends GelTable | GelViewBase`). The constraints are enforced
        // at call sites, so the functions are not interchangeable. Distinct keys,
        // no finding.
        let dir = tempfile::tempdir().unwrap();
        let a = write(
            &dir,
            "sqlite-core/alias.ts",
            "export function alias<TTable extends SQLiteTable | SQLiteViewBase, TAlias extends string>(\n  table: TTable,\n  alias: TAlias,\n): BuildAliasTable<TTable, TAlias> {\n  return new Proxy(table, new TableAliasProxyHandler(alias, false)) as any;\n}\n",
        );
        let b = write(
            &dir,
            "gel-core/alias.ts",
            "export function alias<TTable extends GelTable | GelViewBase, TAlias extends string>(\n  table: TTable,\n  alias: TAlias,\n): BuildAliasTable<TTable, TAlias> {\n  return new Proxy(table, new TableAliasProxyHandler(alias, false)) as any;\n}\n",
        );
        assert!(
            run(&[&a, &b]).is_empty(),
            "different generic constraints are not duplicates"
        );
    }

    #[test]
    fn same_name_same_generic_constraints_same_body_still_flagged() {
        // Acceptance: identical generic constraints, signature, and body across
        // files is a genuine copy-paste and is still flagged. Including the
        // generic constraints in the fingerprint only splits buckets that differ
        // in generics; it must not stop flagging real duplicates.
        let dir = tempfile::tempdir().unwrap();
        let f = "export function alias<TTable extends SQLiteTable | SQLiteViewBase, TAlias extends string>(\n  table: TTable,\n  alias: TAlias,\n): BuildAliasTable<TTable, TAlias> {\n  return new Proxy(table, new TableAliasProxyHandler(alias, false)) as any;\n}\n";
        let a = write(&dir, "a/alias.ts", f);
        let b = write(&dir, "b/alias.ts", f);
        let diags = run(&[&a, &b]);
        assert_eq!(
            diags.len(),
            1,
            "identical generics + signature + body is still a duplicate"
        );
        assert!(diags[0].message.contains("`alias`"));
    }

    #[test]
    fn same_name_same_signature_same_body_still_flagged() {
        // Acceptance: identical name, signature, and body across files is a
        // genuine copy-paste and is still flagged.
        let dir = tempfile::tempdir().unwrap();
        let f = "\
function toOption(e: ScopeEntity): Option {
  const value = e.id;
  const label = e.name;
  return { value, label };
}
";
        let a = write(&dir, "a.ts", f);
        let b = write(&dir, "b.ts", f);
        let diags = run(&[&a, &b]);
        assert_eq!(
            diags.len(),
            1,
            "identical signature + body is still a duplicate"
        );
        assert!(diags[0].message.contains("`toOption`"));
    }

    #[test]
    fn relaxed_dir_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "samples/a.ts", CELL_TO_STRING);
        let b = write(&dir, "samples/b.ts", CELL_TO_STRING);
        assert!(run(&[&a, &b]).is_empty(), "fixture/sample dirs are exempt");
    }

    #[test]
    fn fuzz_harness_dir_not_flagged() {
        // Issue #7060: a fuzz harness deliberately copies the function under test.
        // The fuzz dir is dropped from the corpus, so the src-side function — whose
        // only partner is the fuzz copy — is not flagged.
        let dir = tempfile::tempdir().unwrap();
        let src = write(&dir, "src/util.ts", CELL_TO_STRING);
        let fuzz = write(&dir, "fuzz/fuzz_targets/harness.ts", CELL_TO_STRING);
        assert!(
            run(&[&src, &fuzz]).is_empty(),
            "fuzz-harness function copies are exempt"
        );
    }

    #[test]
    fn generated_content_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let gen_src = format!("// @generated\n{CELL_TO_STRING}");
        let a = write(&dir, "a.ts", &gen_src);
        let b = write(&dir, "b.ts", &gen_src);
        assert!(run(&[&a, &b]).is_empty(), "@generated files are exempt");
    }

    #[test]
    fn rust_fn_copied_across_crates_is_flagged() {
        // Issue #8476: this `pool()` sat in 27 test crates.
        let dir = tempfile::tempdir().unwrap();
        let pool = "\
async fn pool() -> PgPool {
    let url = std::env::var(\"DATABASE_URL\").expect(\"DATABASE_URL set for integration tests\");
    let pool = PgPool::connect(&url).await.expect(\"connect\");
    sqlx::migrate!(\"../../migrations\")
        .run(&pool)
        .await
        .expect(\"migrate\");
    pool
}
";
        write(&dir, "libs/a/Cargo.toml", "");
        write(&dir, "libs/b/Cargo.toml", "");
        let a = write(&dir, "libs/a/tests/db.rs", pool);
        let b = write(&dir, "libs/b/tests/db.rs", pool);
        let diags = run(&[&a, &b]);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(*diags[0].path, *b.path);
        assert!(diags[0].message.starts_with("Duplicate function `pool`"));
        assert!(diags[0].message.contains("libs/a/tests/db.rs"));
    }

    #[test]
    fn rust_impl_method_copy_is_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let src = "\
impl Store {
    fn load(&self, key: &str) -> Option<String> {
        let guard = self.map.lock().unwrap();
        let value = guard.get(key).cloned();
        value.filter(|v| !v.is_empty())
    }
}
";
        let a = write(&dir, "a.rs", src);
        let b = write(&dir, "b.rs", src);
        let diags = run(&[&a, &b]);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(*diags[0].path, *b.path);
    }

    #[test]
    fn rust_same_method_in_impls_of_different_types_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(
            &dir,
            "a.rs",
            "\
impl fmt::Display for A {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, \"{}-{}\", self.id, self.name)
    }
}
",
        );
        let b = write(
            &dir,
            "b.rs",
            "\
impl fmt::Display for B {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, \"{}-{}\", self.id, self.name)
    }
}
",
        );
        assert!(run(&[&a, &b]).is_empty());
    }

    const USE_CRATE_CALLER: &str = "\
use crate::db::helper;

fn run_query(id: u32) -> u32 {
    let first = helper(id);
    let second = helper(first + 1);
    first + second + id
}
";

    #[test]
    fn rust_use_crate_callee_across_crates_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "libs/a/Cargo.toml", "");
        write(&dir, "libs/b/Cargo.toml", "");
        let a = write(&dir, "libs/a/src/q.rs", USE_CRATE_CALLER);
        let b = write(&dir, "libs/b/src/q.rs", USE_CRATE_CALLER);
        assert!(run(&[&a, &b]).is_empty());
    }

    #[test]
    fn rust_inline_crate_path_across_crates_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "libs/a/Cargo.toml", "");
        write(&dir, "libs/b/Cargo.toml", "");
        let caller = "\
fn run_query(id: u32) -> u32 {
    let first = crate::db::helper(id);
    let second = crate::db::helper(first + 1);
    first + second + id
}
";
        let a = write(&dir, "libs/a/src/q.rs", caller);
        let b = write(&dir, "libs/b/src/q.rs", caller);
        assert!(run(&[&a, &b]).is_empty());
    }

    #[test]
    fn rust_crate_struct_literal_across_crates_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "libs/a/Cargo.toml", "");
        write(&dir, "libs/b/Cargo.toml", "");
        let caller = "\
fn make(id: u32) -> u32 {
    let cfg = crate::Config { id, retries: 3 };
    cfg.id + cfg.retries + id
}
";
        let a = write(&dir, "libs/a/src/q.rs", caller);
        let b = write(&dir, "libs/b/src/q.rs", caller);
        assert!(run(&[&a, &b]).is_empty());
    }

    #[test]
    fn rust_crate_typed_param_keeps_body_guard() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "libs/a/Cargo.toml", "");
        write(&dir, "libs/b/Cargo.toml", "");
        let caller = "\
fn run_query(p: &crate::db::Pool, id: u32) -> u32 {
    let first = crate::db::helper(p, id);
    first + id + 1
}
";
        let a = write(&dir, "libs/a/src/q.rs", caller);
        let b = write(&dir, "libs/b/src/q.rs", caller);
        assert!(run(&[&a, &b]).is_empty());
    }

    #[test]
    fn rust_use_crate_callee_within_one_crate_is_flagged() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "libs/a/Cargo.toml", "");
        let a = write(&dir, "libs/a/src/q1.rs", USE_CRATE_CALLER);
        let b = write(&dir, "libs/a/src/q2.rs", USE_CRATE_CALLER);
        let diags = run(&[&a, &b]);
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn rust_copy_without_manifest_is_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let src = "\
fn total(items: &[u32]) -> u32 {
    let mut sum = 0;
    for item in items {
        sum += item * 2;
    }
    sum
}
";
        let a = write(&dir, "a.rs", src);
        let b = write(&dir, "b.rs", src);
        let diags = run(&[&a, &b]);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(*diags[0].path, *b.path);
    }

    #[test]
    fn rust_divergent_use_path_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let body = "\
fn open(url: &str) -> Conn {
    let conn = connect(url);
    conn.set_timeout(30);
    conn
}
";
        let a = write(&dir, "a.rs", &format!("use a::connect;\n\n{body}"));
        let b = write(&dir, "b.rs", &format!("use b::connect;\n\n{body}"));
        assert!(run(&[&a, &b]).is_empty());
    }

    #[test]
    fn rust_divergent_private_callee_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir, "libs/a/Cargo.toml", "");
        write(&dir, "libs/b/Cargo.toml", "");
        let caller = "\
fn compute(id: u32) -> u32 {
    let first = helper();
    let second = helper() + id;
    first + second + id
}
";
        let a = write(
            &dir,
            "libs/a/src/c.rs",
            &format!("{caller}\nfn helper() -> u32 {{\n    1\n}}\n"),
        );
        let b = write(
            &dir,
            "libs/b/src/c.rs",
            &format!("{caller}\nfn helper() -> u32 {{\n    2\n}}\n"),
        );
        assert!(run(&[&a, &b]).is_empty());
    }

    #[test]
    fn rust_renamed_copy_is_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(
            &dir,
            "a.rs",
            "\
fn load_rows(limit: usize) -> Vec<u32> {
    let rows = fetch_all();
    rows.into_iter().take(limit).collect()
}
",
        );
        let b = write(
            &dir,
            "b.rs",
            "\
fn fetch_rows(max: usize) -> Vec<u32> {
    let items = fetch_all();
    items.into_iter().take(max).collect()
}
",
        );
        let diags = run(&[&a, &b]);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("renamed copy"));
        assert!(diags[0].message.contains("load_rows"));
    }

    #[test]
    fn rust_renamed_nested_fn_copy_is_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(
            &dir,
            "a.rs",
            "\
fn total(xs: &[u32]) -> u32 {
    fn step(x: u32) -> u32 { x + 1 }
    xs.iter().map(|x| step(*x)).sum()
}
",
        );
        let b = write(
            &dir,
            "b.rs",
            "\
fn sum_all(xs: &[u32]) -> u32 {
    fn bump(x: u32) -> u32 { x + 1 }
    xs.iter().map(|x| bump(*x)).sum()
}
",
        );
        let diags = run(&[&a, &b]);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("renamed copy"));
    }

    #[test]
    fn minified_bundle_not_flagged() {
        // Issue #5114: jsrsasign ships `*-min.js` bundles that inline every source
        // function. A duplicate where one side lives in a `-min.js` bundle is a
        // build artifact, not authored duplication, so it must not be reported.
        let dir = tempfile::tempdir().unwrap();
        let src = write(&dir, "src/util.js", CELL_TO_STRING);
        let bundle = write(&dir, "jsrsasign-all-min.js", CELL_TO_STRING);
        assert!(
            run(&[&src, &bundle]).is_empty(),
            "a duplicate involving a -min.js bundle is exempt"
        );
    }

    #[test]
    fn dot_min_bundle_not_flagged() {
        // The canonical `.min.js` naming is equally a build artifact.
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "min/base64x-1.1.min.js", CELL_TO_STRING);
        let b = write(&dir, "npm/lib/base64x-1.1.min.js", CELL_TO_STRING);
        assert!(run(&[&a, &b]).is_empty(), "two .min.js bundles are exempt");
    }

    #[test]
    fn webpack_bundle_not_flagged() {
        // Webpack-style `*.bundle.js` artifacts are equally machine-emitted.
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "dist/app.bundle.js", CELL_TO_STRING);
        let b = write(&dir, "src/util.js", CELL_TO_STRING);
        assert!(run(&[&a, &b]).is_empty(), "a .bundle.js artifact is exempt");
    }

    #[test]
    fn real_source_still_flagged_alongside_min_in_name() {
        // A real source file whose name merely contains `min` (e.g. `admin.js`)
        // must stay linted: the duplicate across two authored files is reported.
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "src/admin.js", CELL_TO_STRING);
        let b = write(&dir, "src/reader.js", CELL_TO_STRING);
        let diags = run(&[&a, &b]);
        assert_eq!(
            diags.len(),
            1,
            "duplicates across real source files are still flagged"
        );
        assert!(diags[0].message.contains("`cellToString`"));
    }

    #[test]
    fn single_file_is_noop() {
        let f = SourceFile {
            path: PathBuf::from("/tmp/only.ts"),
            language: Language::TypeScript,
        };
        assert!(run(&[&f]).is_empty());
    }

    #[test]
    fn private_helper_across_packages_not_flagged() {
        // Issue #5777 (tonaljs/tonal): a file-private helper (`ascR`) is copied
        // into two separate published npm packages to stay self-contained and
        // avoid a cross-package dependency cycle. There is no importable surface
        // to share, so it must not be flagged.
        let dir = tempfile::tempdir().unwrap();
        write_pkg(&dir, "packages/collection", "@tonaljs/collection");
        write_pkg(&dir, "packages/array", "@tonaljs/array");
        let a = write(&dir, "packages/collection/index.ts", PRIVATE_HELPER);
        let b = write(&dir, "packages/array/index.ts", PRIVATE_HELPER);
        assert!(
            run(&[&a, &b]).is_empty(),
            "a file-private helper copied across npm packages is exempt"
        );
    }

    #[test]
    fn private_helper_same_package_still_flagged() {
        // Within one package a file-private helper is trivially extractable to a
        // local module and imported, so the duplicate is still a smell.
        let dir = tempfile::tempdir().unwrap();
        write_pkg(&dir, "packages/array", "@tonaljs/array");
        let a = write(&dir, "packages/array/asc.ts", PRIVATE_HELPER);
        let b = write(&dir, "packages/array/range.ts", PRIVATE_HELPER);
        let diags = run(&[&a, &b]);
        assert_eq!(
            diags.len(),
            1,
            "intra-package private duplicates are still flagged"
        );
        assert!(diags[0].message.contains("`ascR`"));
    }

    #[test]
    fn exported_function_across_packages_still_flagged() {
        // An *exported* function duplicated across packages is genuinely
        // hoistable into a shared package, so cross-package alone does not exempt
        // it — the export gives an importable surface.
        let dir = tempfile::tempdir().unwrap();
        write_pkg(&dir, "packages/collection", "@tonaljs/collection");
        write_pkg(&dir, "packages/array", "@tonaljs/array");
        let exported = format!("export {PRIVATE_HELPER}");
        let a = write(&dir, "packages/collection/index.ts", &exported);
        let b = write(&dir, "packages/array/index.ts", &exported);
        let diags = run(&[&a, &b]);
        assert_eq!(
            diags.len(),
            1,
            "exported cross-package duplicates are still flagged"
        );
        assert!(diags[0].message.contains("`ascR`"));
    }

    // A platform entry's `serve`, parameterized by the runtime package it calls
    // through the `srvxServe` alias.
    fn serve_entry(specifier: &str) -> String {
        format!(
            "import {{ serve as srvxServe }} from \"{specifier}\";\n\
             export function serve(app: H3, options?: ServerOptions): Server {{\n\
            \x20 freezeApp(app);\n\
            \x20 return srvxServe({{ fetch: app.fetch, ...options }});\n\
             }}\n"
        )
    }

    #[test]
    fn divergent_import_specifier_not_flagged() {
        // Issue #6394 (unjs/h3): `h3/src/_entries/{bun,node}.ts` carry
        // byte-identical `serve` bodies, each calling `srvxServe` aliased from a
        // different runtime package (`srvx/bun` vs `srvx/node`). The platform is
        // encoded in the import path, not a parameter, so they cannot be hoisted
        // to one shared module — not a true duplicate.
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "bun.ts", &serve_entry("srvx/bun"));
        let b = write(&dir, "node.ts", &serve_entry("srvx/node"));
        assert!(
            run(&[&a, &b]).is_empty(),
            "identical bodies whose alias resolves to different packages are exempt"
        );
    }

    #[test]
    fn same_import_specifier_still_flagged() {
        // Negative control: when the same-named alias resolves to the *same*
        // package in both files, there is no divergence and the copy-paste is a
        // genuine duplicate — still flagged.
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.ts", &serve_entry("srvx/node"));
        let b = write(&dir, "b.ts", &serve_entry("srvx/node"));
        let diags = run(&[&a, &b]);
        assert_eq!(diags.len(), 1, "same import specifier is still a duplicate");
        assert!(diags[0].message.contains("`serve`"));
    }

    #[test]
    fn pure_body_without_imports_still_flagged() {
        // Negative control: a hoistable pure helper referencing no imports (only
        // params, locals, and globals) is a genuine duplicate. This proves the
        // exemption is keyed on import-source divergence, not a blanket pass.
        let pure = "\
export function shallowEqual(a: Record<string, unknown>, b: Record<string, unknown>): boolean {
  const keysA = Object.keys(a);
  const keysB = Object.keys(b);
  if (keysA.length !== keysB.length) return false;
  for (const key of keysA) {
    if (a[key] !== b[key]) return false;
  }
  return true;
}
";
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.ts", pure);
        let b = write(&dir, "b.ts", pure);
        let diags = run(&[&a, &b]);
        assert_eq!(
            diags.len(),
            1,
            "an import-free pure duplicate is still flagged"
        );
        assert!(diags[0].message.contains("`shallowEqual`"));
    }

    // A framework-adapter package's thin public hook: an exported `useMachine`
    // delegating to a package-local `useActor` imported from `specifier`.
    fn use_machine_entry(specifier: &str) -> String {
        format!(
            "import {{ useActor }} from \"{specifier}\";\n\
             export function useMachine(machine: AnyStateMachine, ...opts: unknown[]): Actor {{\n\
            \x20 const actor = useActor(machine, opts);\n\
            \x20 return actor;\n\
             }}\n"
        )
    }

    #[test]
    fn relative_import_delegation_across_packages_not_flagged() {
        // Issue #6277 (statelyai/xstate): framework-adapter packages
        // (`@xstate/svelte`, `@xstate/solid`) each export an identical thin
        // `useMachine` whose body delegates to a package-LOCAL `useActor`
        // imported via a relative specifier. The same `./useActor` text resolves
        // to a different framework-specific file per package, so the bodies
        // cannot be hoisted into one shared module — not a true duplicate.
        let dir = tempfile::tempdir().unwrap();
        write_pkg(&dir, "packages/xstate-svelte", "@xstate/svelte");
        write_pkg(&dir, "packages/xstate-solid", "@xstate/solid");
        let a = write(
            &dir,
            "packages/xstate-svelte/src/useMachine.ts",
            &use_machine_entry("./useActor"),
        );
        let b = write(
            &dir,
            "packages/xstate-solid/src/useMachine.ts",
            &use_machine_entry("./useActor"),
        );
        assert!(
            run(&[&a, &b]).is_empty(),
            "exported hooks delegating to a package-local relative import are exempt"
        );
    }

    #[test]
    fn pure_export_across_packages_still_flagged() {
        // Negative control for #6277: a pure exported helper (`shallowEqual`) with
        // no imports is genuinely hoistable to a shared package, so duplicating it
        // across packages stays a smell — the exemption is keyed on delegation to
        // a package-local relative import, not on the package boundary alone.
        let pure = "\
export function shallowEqual(a: Record<string, unknown>, b: Record<string, unknown>): boolean {
  const keysA = Object.keys(a);
  const keysB = Object.keys(b);
  if (keysA.length !== keysB.length) return false;
  for (const key of keysA) {
    if (a[key] !== b[key]) return false;
  }
  return true;
}
";
        let dir = tempfile::tempdir().unwrap();
        write_pkg(&dir, "packages/xstate-react", "@xstate/react");
        write_pkg(&dir, "packages/xstate-store", "@xstate/store");
        let a = write(&dir, "packages/xstate-react/src/shallowEqual.ts", pure);
        let b = write(&dir, "packages/xstate-store/src/shallowEqual.ts", pure);
        let diags = run(&[&a, &b]);
        assert_eq!(
            diags.len(),
            1,
            "a pure cross-package duplicate is still flagged"
        );
        assert!(diags[0].message.contains("`shallowEqual`"));
    }

    #[test]
    fn relative_import_delegation_same_package_still_flagged() {
        // Within one package the two relative `./useActor` imports resolve to the
        // same file, so the delegating hook is trivially hoistable to a local
        // module and the duplicate is still a smell.
        let dir = tempfile::tempdir().unwrap();
        write_pkg(&dir, "packages/xstate-svelte", "@xstate/svelte");
        let a = write(
            &dir,
            "packages/xstate-svelte/src/useMachine.ts",
            &use_machine_entry("./useActor"),
        );
        let b = write(
            &dir,
            "packages/xstate-svelte/src/useMachineAlias.ts",
            &use_machine_entry("./useActor"),
        );
        let diags = run(&[&a, &b]);
        assert_eq!(
            diags.len(),
            1,
            "intra-package relative-delegating duplicates are still flagged"
        );
        assert!(diags[0].message.contains("`useMachine`"));
    }

    #[test]
    fn bare_import_delegation_across_packages_still_flagged() {
        // Negative control for #6277: a shared body free-var imported from a
        // bare/external package resolves to the same module in both packages — no
        // package-local divergence — so the cross-package duplicate is genuinely
        // hoistable and still flags.
        let dir = tempfile::tempdir().unwrap();
        write_pkg(&dir, "packages/a", "@scope/a");
        write_pkg(&dir, "packages/b", "@scope/b");
        let a = write(
            &dir,
            "packages/a/src/useMachine.ts",
            &use_machine_entry("xstate"),
        );
        let b = write(
            &dir,
            "packages/b/src/useMachine.ts",
            &use_machine_entry("xstate"),
        );
        let diags = run(&[&a, &b]);
        assert_eq!(
            diags.len(),
            1,
            "a bare-import cross-package duplicate is still flagged"
        );
        assert!(diags[0].message.contains("`useMachine`"));
    }

    // An adapter error module mirroring prisma's `adapter-neon` /
    // `adapter-better-sqlite3`: a byte-identical exported `convertDriverError`
    // delegating to module-local `isDriverError`/`mapDriverError` whose bodies map
    // driver-specific error codes and so differ per adapter.
    fn adapter_errors(guard: &str, map_arm: &str) -> String {
        format!(
            "function isDriverError(error: unknown): boolean {{\n\
            \x20 return {guard};\n\
             }}\n\
             function mapDriverError(error: DriverError): MappedError {{\n\
            \x20 switch (error.code) {{\n\
            \x20   {map_arm}\n\
            \x20   default:\n\
            \x20     return {{ kind: \"Unknown\" }};\n\
            \x20 }}\n\
             }}\n\
             export function convertDriverError(error: unknown): DriverAdapterErrorObject {{\n\
            \x20 if (isDriverError(error)) {{\n\
            \x20   return {{ originalCode: error.code, originalMessage: error.message, ...mapDriverError(error) }};\n\
            \x20 }}\n\
            \x20 throw error;\n\
             }}\n"
        )
    }

    #[test]
    fn module_local_divergent_delegate_not_flagged() {
        // Issue #6902 (prisma/prisma): `adapter-neon` and `adapter-better-sqlite3`
        // each export a byte-identical `convertDriverError` whose body delegates to
        // a module-local `isDriverError`/`mapDriverError` defined differently per
        // file (PostgreSQL vs SQLite error mapping). Hoisting `convertDriverError`
        // into a shared module would rebind the callees to the shared versions and
        // break both adapters — not a true duplicate.
        let dir = tempfile::tempdir().unwrap();
        let neon = adapter_errors(
            "typeof error === \"object\" && error !== null && \"severity\" in error",
            "case \"22001\":\n      return { kind: \"LengthMismatch\", column: error.column };",
        );
        let sqlite = adapter_errors(
            "error instanceof Error && error.name === \"SqliteError\"",
            "case \"SQLITE_BUSY\":\n      return { kind: \"SocketTimeout\" };",
        );
        let a = write(&dir, "adapter-neon/src/errors.ts", &neon);
        let b = write(&dir, "adapter-better-sqlite3/src/errors.ts", &sqlite);
        assert!(
            run(&[&a, &b]).is_empty(),
            "a body delegating to divergent module-local callees is exempt"
        );
    }

    #[test]
    fn shared_imported_delegate_still_flagged() {
        // Negative control for #6902: the same delegating `convertDriverError`, but
        // `isDriverError`/`mapDriverError` are *imported* from a shared module under
        // the same specifier in both files. The callees resolve to one shared
        // implementation, so the function is genuinely hoistable and stays flagged —
        // proving the exemption is keyed on module-local divergence, not on
        // delegation alone.
        let dir = tempfile::tempdir().unwrap();
        let f = "import { isDriverError, mapDriverError } from \"./shared\";\n\
                 export function convertDriverError(error: unknown): DriverAdapterErrorObject {\n\
                \x20 if (isDriverError(error)) {\n\
                \x20   return { originalCode: error.code, originalMessage: error.message, ...mapDriverError(error) };\n\
                \x20 }\n\
                \x20 throw error;\n\
                 }\n";
        let a = write(&dir, "a.ts", f);
        let b = write(&dir, "b.ts", f);
        let diags = run(&[&a, &b]);
        assert_eq!(
            diags.len(),
            1,
            "an imported shared delegate stays a duplicate"
        );
        assert!(diags[0].message.contains("`convertDriverError`"));
    }

    #[test]
    fn recursive_private_helper_still_flagged() {
        // A recursive file-private helper copied verbatim references its own name,
        // which is itself a top-level module-local declaration. The self-reference
        // resolves to the same duplicated body in both files, so it is not a
        // divergence: the own name is excluded and the duplicate stays flagged.
        let dir = tempfile::tempdir().unwrap();
        let f = "\
function deepClone(value: unknown): unknown {
  if (Array.isArray(value)) return value.map((v) => deepClone(v));
  if (value && typeof value === \"object\") {
    const out: Record<string, unknown> = {};
    for (const key of Object.keys(value)) out[key] = deepClone(value[key]);
    return out;
  }
  return value;
}
";
        let a = write(&dir, "a.ts", f);
        let b = write(&dir, "b.ts", f);
        let diags = run(&[&a, &b]);
        assert_eq!(
            diags.len(),
            1,
            "a recursive private helper is still a duplicate"
        );
        assert!(diags[0].message.contains("`deepClone`"));
    }

    #[test]
    fn recursive_exported_vs_private_still_flagged() {
        // Locks the own-name exclusion on its load-bearing path: export status is
        // not part of the bucket key, so a recursive function exported in one file
        // and private in the other still buckets together. The private side lists
        // its own name in `module_local_decls` while the exported side does not, so
        // without excluding the shared name the self-reference would read as a
        // one-sided divergence and wrongly exempt this genuine duplicate.
        let dir = tempfile::tempdir().unwrap();
        let body = "\
function factorial(n: number): number {
  if (n <= 1) return 1;
  return n * factorial(n - 1);
}
";
        let a = write(&dir, "a.ts", &format!("export {body}"));
        let b = write(&dir, "b.ts", body);
        let diags = run(&[&a, &b]);
        assert_eq!(
            diags.len(),
            1,
            "a recursive duplicate exported in one file is still flagged"
        );
        assert!(diags[0].message.contains("`factorial`"));
    }

    #[test]
    fn const_arrow_divergent_module_local_not_flagged() {
        // The divergent module-local callee may itself be an arrow/`const`
        // binding, not only a `function` declaration. Two byte-identical exported
        // `convertDriverError`s each delegate to a `const mapDriverError = (…) =>`
        // whose body differs per file, so they are not interchangeable.
        let dir = tempfile::tempdir().unwrap();
        let module = |arm: &str| {
            format!(
                "const mapDriverError = (error: DriverError): MappedError => {{\n\
                \x20 switch (error.code) {{\n\
                \x20   {arm}\n\
                \x20   default:\n\
                \x20     return {{ kind: \"Unknown\" }};\n\
                \x20 }}\n\
                 }};\n\
                 export function convertDriverError(error: DriverError): MappedError {{\n\
                \x20 const mapped = mapDriverError(error);\n\
                \x20 return {{ ...mapped, originalCode: error.code }};\n\
                 }}\n"
            )
        };
        let a = write(
            &dir,
            "neon.ts",
            &module("case \"22001\":\n      return { kind: \"LengthMismatch\" };"),
        );
        let b = write(
            &dir,
            "sqlite.ts",
            &module("case \"SQLITE_BUSY\":\n      return { kind: \"SocketTimeout\" };"),
        );
        assert!(
            run(&[&a, &b]).is_empty(),
            "a divergent const-arrow module-local callee is exempt"
        );
    }

    #[test]
    fn identical_module_local_delegate_still_flagged() {
        // Negative control: when the module-local callee is byte-identical in both
        // files, the wrapper is genuinely hoistable alongside it, so both the
        // wrapper and the shared helper stay flagged. Proves the exemption keys on
        // the callee actually *diverging*, not on delegation to a module-local
        // name per se.
        let dir = tempfile::tempdir().unwrap();
        let f = "\
function helper(value: number): number {
  const scaled = value * 2;
  return scaled + 1;
}
export function compute(input: number): number {
  const base = helper(input);
  return base + helper(base);
}
";
        let a = write(&dir, "a.ts", f);
        let b = write(&dir, "b.ts", f);
        let diags = run(&[&a, &b]);
        // Both the wrapper `compute` and the shared `helper` are real duplicates.
        let names: Vec<&str> = diags.iter().map(|d| d.message.as_str()).collect();
        assert!(
            names.iter().any(|m| m.contains("`compute`")),
            "the wrapper delegating to an identical module-local helper is still flagged"
        );
        assert!(
            names.iter().any(|m| m.contains("`helper`")),
            "the identical module-local helper is still flagged"
        );
    }

    // A Vue component whose `setup(props)` declares a nested `handleKeydown`
    // capturing `props` and a `const { onStackTop } = useStack(…, zarg)`. The
    // `useStack` z-index argument (`zarg`) varies per component while
    // `handleKeydown`'s body is byte-identical.
    fn keydown_component(zarg: &str) -> String {
        format!(
            "import {{ defineComponent }} from \"vue\";\n\
             import {{ call, useStack }} from \"../shared\";\n\
             const zIndex = 100;\n\
             const normalizedZIndex = 200;\n\
             export default defineComponent({{\n\
            \x20 setup(props) {{\n\
            \x20   const {{ onStackTop }} = useStack(() => props.show, {zarg});\n\
            \x20   function handleKeydown(event: KeyboardEvent) {{\n\
            \x20     if (!onStackTop() || event.key !== \"Escape\" || !props.show) return;\n\
            \x20     call(props.onKeyEscape);\n\
            \x20     if (!props.closeOnKeyEscape) return;\n\
            \x20     call(props[\"onUpdate:show\"], false);\n\
            \x20   }}\n\
            \x20   return {{ handleKeydown }};\n\
            \x20 }},\n\
             }});\n"
        )
    }

    #[test]
    fn nested_closure_capturing_enclosing_scope_not_flagged() {
        // Issue #7338 (varletjs/varlet): `Popup.tsx` and `Overlay.tsx` each nest a
        // byte-identical `handleKeydown` inside their `setup(props)`. The body
        // captures `props` (the setup parameter) and `onStackTop` (a `const`
        // destructured from a per-component `useStack(…)` call, built from
        // `normalizedZIndex` in one file and `zIndex` in the other). The captures
        // differ per component, so the closures are not interchangeable and cannot
        // be hoisted into a shared module without changing their signature — not a
        // true duplicate.
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "overlay/Overlay.tsx", &keydown_component("zIndex"));
        let b = write(
            &dir,
            "popup/Popup.tsx",
            &keydown_component("normalizedZIndex"),
        );
        assert!(
            run(&[&a, &b]).is_empty(),
            "a nested closure capturing enclosing-scope bindings is exempt"
        );
    }

    #[test]
    fn module_scope_no_capture_helper_still_flagged() {
        // Negative control for #7338: a byte-identical *module-scope* helper with
        // no enclosing-scope captures (only its own parameters and locals) is
        // genuinely hoistable, so the copy-paste stays a smell. Proves the
        // exemption keys on the nested-and-captures signal, not on any nesting or
        // free-variable presence alone.
        let helper = "\
function helper(a: number, b: number): number {
  const sum = a + b;
  const scaled = sum * 2;
  return scaled - a;
}
";
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.ts", helper);
        let b = write(&dir, "b.ts", helper);
        let diags = run(&[&a, &b]);
        assert_eq!(
            diags.len(),
            1,
            "a module-scope no-capture duplicate is still flagged"
        );
        assert!(diags[0].message.contains("`helper`"));
    }

    #[test]
    fn renamed_copy_using_a_binding_before_its_declaration_is_flagged() {
        // `lineTotal` is called before the nested declaration that binds it, so
        // its first use must already read as bound.
        let dir = tempfile::tempdir().unwrap();
        let original = "\
export function priceOf(items: Item[]): number {
  return items.map(lineTotal).reduce((sum, next) => sum + next, 0);
  function lineTotal(item: Item): number {
    return item.price * item.qty;
  }
}
";
        let renamed = original
            .replace("priceOf", "costOf")
            .replace("lineTotal", "rowTotal")
            .replace("items", "entries")
            .replace("item", "entry");
        let a = write(&dir, "a.ts", original);
        let b = write(&dir, "b.ts", &renamed);
        let diags = run(&[&a, &b]);
        assert!(
            diags
                .iter()
                .any(|d| d.message.contains("`costOf` is a renamed copy of `priceOf`")),
            "{diags:?}"
        );
    }

    /// A function whose body holds a parse error wrapping `helper`.
    fn body_with_error_node(import: &str, helper: &str) -> String {
        format!(
            "{import}export function load(id: string): string {{\n\
            \x20 const row = fetchRow(id);\n\
            \x20 const text = render(row) {helper};\n\
            \x20 return text.trim() + row.name;\n\
             }}\n"
        )
    }

    #[test]
    fn tokens_inside_an_error_node_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.ts", &body_with_error_node("", "helperA"));
        let b = write(&dir, "b.ts", &body_with_error_node("", "helperB"));
        let diags = run(&[&a, &b]);
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn identifier_inside_an_error_node_still_checks_its_import() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(
            &dir,
            "a.ts",
            &body_with_error_node("import { helper } from \"pkg-a\";\n", "helper"),
        );
        let b = write(
            &dir,
            "b.ts",
            &body_with_error_node("import { helper } from \"pkg-b\";\n", "helper"),
        );
        assert!(run(&[&a, &b]).is_empty());
    }

    /// A method under `impl<T: Clone> Source<T> for <owner><T>`, with `key`
    /// renamed to `param`.
    fn generic_impl_method(owner: &str, param: &str) -> String {
        format!(
            "impl<T: Clone> Source<T> for {owner}<T> {{\n\
            \x20   fn fetch(&self, {param}: &str) -> Option<T> {{\n\
            \x20       let guard = self.map.lock().unwrap();\n\
            \x20       guard.get({param}).cloned().filter(|v| v.is_ready())\n\
            \x20   }}\n\
             }}\n"
        )
    }

    #[test]
    fn rust_renamed_method_in_same_generic_impl_is_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.rs", &generic_impl_method("Store", "key"));
        let b = write(&dir, "b.rs", &generic_impl_method("Store", "id"));
        let diags = run(&[&a, &b]);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("renamed copy"));
    }

    #[test]
    fn rust_renamed_method_in_other_generic_impl_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.rs", &generic_impl_method("Store", "key"));
        let b = write(&dir, "b.rs", &generic_impl_method("Cache", "id"));
        assert!(run(&[&a, &b]).is_empty());
    }

    /// `notify` nested in an arrow that binds `prefix`, then returned as `returned`.
    fn nested_notify(returned: &str) -> String {
        format!(
            "export const setup = (prefix: string) => {{\n\
            \x20 const notify = (msg: string) => {{\n\
            \x20   const line = `${{prefix}}: ${{msg}}`;\n\
            \x20   console.log(line.trim(), msg.length);\n\
            \x20 }};\n\
            \x20 return {returned};\n\
             }};\n"
        )
    }

    #[test]
    fn nested_const_arrow_capturing_outer_parameter_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.ts", &nested_notify("notify"));
        let b = write(&dir, "b.ts", &nested_notify("{ notify }"));
        assert!(run(&[&a, &b]).is_empty());
    }

    #[test]
    fn top_level_const_arrow_copy_still_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let src = "\
export const notify = (prefix: string, msg: string) => {
  const line = `${prefix}: ${msg}`;
  console.log(line.trim(), msg.length);
};
";
        let a = write(&dir, "a.ts", src);
        let b = write(&dir, "b.ts", src);
        assert_eq!(run(&[&a, &b]).len(), 1);
    }

    /// An exported `total` delegating to a private callee too small to be
    /// compared on its own.
    fn total_with_tiny_callee(factor: &str) -> String {
        format!(
            "function scale(n: number): number {{\n\
            \x20 return n * {factor};\n\
             }}\n\
             export function total(xs: number[]): number {{\n\
            \x20 return xs.map(scale).reduce((sum, next) => sum + next, 0);\n\
             }}\n"
        )
    }

    #[test]
    fn divergent_callee_below_size_gate_not_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.ts", &total_with_tiny_callee("2"));
        let b = write(&dir, "b.ts", &total_with_tiny_callee("3"));
        assert!(run(&[&a, &b]).is_empty());
    }

    #[test]
    fn identical_callee_below_size_gate_still_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(&dir, "a.ts", &total_with_tiny_callee("2"));
        let b = write(&dir, "b.ts", &total_with_tiny_callee("2"));
        let diags = run(&[&a, &b]);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("`total`"));
    }
}
