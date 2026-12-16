//! rust-partial-eq-without-eq backend.
//!
//! Walks every `struct_item` / `enum_item` and reads its outer
//! attributes plus any sibling `impl PartialEq for T` / `impl Eq
//! for T` blocks in the same file. If `PartialEq` is *derived* but
//! `Eq` is missing, we emit a diagnostic at the type definition.
//!
//! Only an *unconditional* `#[derive(...)]` counts. A conditional
//! `#[cfg_attr(test, derive(PartialEq))]` derives `PartialEq` only in
//! builds where the cfg predicate holds, so it is not treated as an
//! unconditional `PartialEq` and does not trigger the rule.
//!
//! The subject is a type that is *effectively public* — reachable from
//! outside the crate. Effective visibility is the product of the item's
//! own `pub` modifier, every enclosing module's, and the `mod` statement
//! that pulls the file in; [`is_effectively_pub`] computes all three, so
//! a `pub(crate)` / `pub(super)` / `pub(in …)` type and a bare-`pub` type
//! confined to a private module are both out of scope, as is every type
//! in a crate with no external consumer at all
//! ([`crate_has_external_consumers`]). On a type no downstream crate can
//! name, a missing `Eq` is unobservable: whoever needs it adds it in
//! place, and the compiler *requires* that — the trait bound is checked,
//! not suggested. Across the crate boundary the orphan rule makes the
//! same fix impossible for the consumer: `impl Eq for upstream::T` is
//! illegal, and `#[derive(Eq)]` on a newtype wrapper still needs
//! `upstream::T: Eq`, so the consumer's only escape is to hand-write
//! `impl Eq` and assert a reflexivity the upstream author declined to
//! document. That asymmetry is what the rule reports, and why it runs at
//! `Severity::Error`. The clippy lint it mirrors is allow-by-default and
//! covers every type whatever its visibility; this rule covers only the
//! subset a consumer cannot fix.
//!
//! Types in a test context (`#[cfg(test)]` module, `#[test]` fn) are
//! skipped: they are throwaway fixtures deriving `PartialEq` only for
//! `assert_eq!`, so a missing `Eq` is not a defect.
//!
//! A type carrying `#[allow(clippy::derive_partial_eq_without_eq)]` — the
//! clippy lint this rule mirrors — is skipped: its author has explicitly
//! opted out of requiring `Eq`, so re-flagging it is double-noise.
//!
//! A *manual* `impl PartialEq` is out of scope: it is the author's
//! explicit opt-out from standard reflexive equality (a hand-written
//! `eq` may be non-reflexive), so we never demand `Eq` for it.
//!
//! A type is flagged only when *every* field type is **provably `Eq`**
//! — the conservative gate that keeps "add `Eq`" compilable. A field
//! type is provably `Eq` when, walking its AST:
//!
//! * it is a non-float primitive, the unit type, or a known-`Eq`
//!   stdlib leaf (`String`, `str`, `PathBuf`, `Path`, `OsString`,
//!   `OsStr`, `bool`, `char`, the integer primitives);
//! * it is a known-`Eq`-when-args-`Eq` stdlib container (`Option`,
//!   `Vec`, `Box`, `Rc`, `Arc`, `VecDeque`, `BTreeMap`, `BTreeSet`,
//!   `HashMap`, `HashSet`, `Cow`) whose every type argument is itself
//!   provably `Eq`;
//! * it is a reference (`&T`), array (`[T; N]`) or tuple `(A, B)`
//!   whose every contained type is provably `Eq`;
//! * it names a locally-defined type not known to force partial-only
//!   equality (resolved via the per-file Eq-incapable memo).
//!
//! Anything else — an `f32` / `f64`, an imported or otherwise unknown
//! bare/path-qualified type, a generic type parameter (`T`), a `dyn` /
//! `impl` / fn-pointer type — is **not** provably `Eq`, so the rule
//! stays silent: it cannot prove `#[derive(Eq)]` would compile. This
//! covers cross-file float-bearing field types (`use crate::Rewrites`)
//! and generic types (`Source<'a, T>`) that the current-file-only
//! resolution can never see.

use rustc_hash::{FxHashMap, FxHashSet};

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::backend::{AstCheck, CheckCtx};
use crate::rules::rust_helpers::{
    crate_has_external_consumers, has_clippy_allow, is_effectively_pub, is_test_code,
};

const KINDS: &[&str] = &["struct_item", "enum_item"];

/// Which of `PartialEq` / `Eq` the file's `impl <Trait> for <Target>`
/// blocks provide for one target type text.
#[derive(Debug, Default, Clone, Copy)]
struct ImplTraits {
    partial_eq: bool,
    eq: bool,
}

/// Per-file facts the rule reads for every visited type, gathered in one
/// tree pass on the first visit so each type costs a hash lookup instead
/// of a whole-tree walk.
#[derive(Debug, Default)]
struct FileTypeIndex {
    /// Names of every `struct_item` / `enum_item` defined in the file.
    local_type_names: FxHashSet<String>,
    /// `impl PartialEq for T` / `impl Eq for T` blocks, keyed by the exact
    /// source text of the impl's target type.
    impls: FxHashMap<String, ImplTraits>,
    /// Local type names that cannot implement `Eq` — either because a field
    /// is (transitively) float-bearing, or because the type is itself
    /// `PartialEq` without `Eq`.
    eq_incapable_names: FxHashSet<String>,
}

type FileTypeIndexState = Option<FileTypeIndex>;

#[derive(Debug)]
pub struct Check;

impl AstCheck for Check {
    fn interested_kinds(&self) -> Option<&'static [&'static str]> {
        Some(KINDS)
    }

    // Only a type with a derived or hand-written `PartialEq` is flagged, and
    // both spell the trait name in the source.
    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["PartialEq"])
    }

    fn create_state(&self) -> Option<Box<dyn std::any::Any>> {
        let index: FileTypeIndexState = None;
        Some(Box::new(index))
    }

    fn visit_node(
        &self,
        node: tree_sitter::Node,
        ctx: &CheckCtx,
        state: Option<&mut dyn std::any::Any>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let source_bytes = ctx.source.as_bytes();
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let Ok(type_name) = name_node.utf8_text(source_bytes) else {
            return;
        };
        // Only harnesses without per-file state reach the fallback, which
        // rebuilds the index on every visit.
        let mut fallback: FileTypeIndexState = None;
        let index = state
            .and_then(|s| s.downcast_mut::<FileTypeIndexState>())
            .unwrap_or(&mut fallback)
            .get_or_insert_with(|| FileTypeIndex::build(root_of(node), source_bytes));
        let derives = collect_derives(node, source_bytes);
        let traits = index.trait_info(type_name, &derives);
        // A hand-written `impl PartialEq` is the author's explicit opt-out
        // from standard reflexive equality; "add `Eq`" is not automatable.
        if traits.partial_eq_is_manual {
            return;
        }
        if !traits.has_partial_eq || traits.has_eq {
            return;
        }
        // A `#[cfg(test)]`-gated type is a throwaway fixture that derives
        // `PartialEq` only for `assert_eq!`; it never ships, so its lack of
        // `Eq` (no `HashSet` / `BTreeSet` use) is not a defect.
        if is_test_code(node, source_bytes, ctx) {
            return;
        }
        // The author opted out of the clippy lint this rule mirrors
        // (`derive_partial_eq_without_eq`), at item, enclosing-module, or
        // file/module scope; deferring to that explicit `#[allow]` / `#[expect]`
        // avoids double-flagging an already-suppressed lint.
        if has_clippy_allow(node, source_bytes, "derive_partial_eq_without_eq") {
            return;
        }
        // Flag only when every field type is provably `Eq`. A field whose
        // `Eq`-ness the rule cannot prove — a float, an imported/unknown
        // type, or a generic type parameter — leaves the type exempt, so
        // we never suggest a non-compilable `#[derive(Eq)]`.
        if !type_def_all_fields_provably_eq(node, source_bytes, index) {
            return;
        }
        // A crate no Rust code can depend on — binary-only, `proc-macro`, or an
        // FFI bridge exporting only a C ABI — has no consumer that could hold
        // the type, so the orphan-rule argument has no subject. This is a
        // memoized manifest lookup, so it runs before the module walk below.
        if !crate_has_external_consumers(ctx.project, ctx.path) {
            return;
        }
        // Only a type a downstream crate can name is in scope. On a
        // crate-private type the orphan rule does not apply, so whoever needs
        // `Eq` adds it in place and the compiler makes them; the omission is
        // unobservable. The check reads the parent module files from disk, so
        // it runs last, on the few types the guards above leave.
        if !is_effectively_pub(node, source_bytes, ctx.project, ctx.path) {
            return;
        }
        diagnostics.push(Diagnostic::at_node(
            std::sync::Arc::clone(&ctx.path_arc),
            &name_node,
            "rust-partial-eq-without-eq",
            format!(
                "`{type_name}` implements `PartialEq` but not `Eq`. \
                 Add `Eq` (derive or manual impl) — `Eq` documents that \
                 equality is reflexive and unlocks `HashSet` / `BTreeSet` \
                 usage."
            ),
            Severity::Error,
        ));
    }
}

/// Whether every field type of the struct/enum is provably `Eq` given the
/// set of known Eq-incapable local type names. An empty struct/enum (no
/// fields) is vacuously all-provably-`Eq`, matching `#[derive(Eq)]` on a
/// field-less type.
fn type_def_all_fields_provably_eq(
    node: tree_sitter::Node,
    source: &[u8],
    index: &FileTypeIndex,
) -> bool {
    field_type_nodes(node)
        .iter()
        .all(|ty| field_type_is_provably_eq(*ty, source, index))
}

/// Leaf type names that are unconditionally `Eq` in std.
const EQ_STDLIB_LEAVES: &[&str] = &[
    "String", "str", "OsString", "OsStr", "PathBuf", "Path", "bool", "char", "u8", "u16", "u32",
    "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize",
];

/// Container type names that are `Eq` iff all their type arguments are
/// `Eq`. (`Cow<'a, T>` is `Eq` iff `T::Owned: Eq`, which holds for every
/// std type these contain.)
const EQ_STDLIB_CONTAINERS: &[&str] = &[
    "Option", "Vec", "Box", "Rc", "Arc", "VecDeque", "BTreeMap", "BTreeSet", "HashMap", "HashSet",
    "Cow",
];

/// Whether a field-type AST node is *provably* `Eq`, i.e. the rule can
/// statically prove `#[derive(Eq)]` would compile for a field of this
/// type. Conservative: any type it cannot prove `Eq` (imported/unknown
/// names, generic params, `dyn` / `impl` / fn-pointers) yields `false`.
fn field_type_is_provably_eq(
    ty: tree_sitter::Node,
    source: &[u8],
    index: &FileTypeIndex,
) -> bool {
    match ty.kind() {
        // A non-float primitive is `Eq`; `f32` / `f64` never are.
        "primitive_type" => ty
            .utf8_text(source)
            .is_ok_and(|text| text != "f32" && text != "f64"),
        // The unit type `()` is `Eq`.
        "unit_type" => true,
        // `&T` / `&mut T` and `[T; N]`: `Eq` iff the referenced/element
        // type is `Eq`. The length expression of an array is not a type.
        "reference_type" | "array_type" => ty
            .child_by_field_name(if ty.kind() == "array_type" {
                "element"
            } else {
                "type"
            })
            .is_some_and(|inner| field_type_is_provably_eq(inner, source, index)),
        // `(A, B)`: `Eq` iff every element type is `Eq`. Elements are the
        // named `_type` children (no field names on a tuple).
        "tuple_type" => named_type_children(ty)
            .all(|elem| field_type_is_provably_eq(elem, source, index)),
        // A bare type name: a known-`Eq` stdlib leaf, or a local type not
        // in the Eq-incapable memo. Anything else (imported/unknown,
        // generic param) is not provably `Eq`.
        "type_identifier" => {
            let Ok(text) = ty.utf8_text(source) else {
                return false;
            };
            EQ_STDLIB_LEAVES.contains(&text)
                || (!index.eq_incapable_names.contains(text)
                    && index.local_type_names.contains(text))
        }
        // A possibly-generic type, e.g. `Option<u32>`, `Vec<T>`,
        // `crate::Rewrites`. Only the known-`Eq` stdlib containers are
        // provably `Eq`, and only when every type argument is `Eq`.
        "generic_type" | "scoped_type_identifier" => {
            generic_container_is_provably_eq(ty, source, index)
        }
        // Unknown/unhandled (`dyn`, `impl`, fn-pointer, raw pointer,
        // lifetime-only, ...): not provably `Eq`.
        _ => false,
    }
}

/// Named type children of a tuple type node, skipping lifetimes.
fn named_type_children(node: tree_sitter::Node) -> impl Iterator<Item = tree_sitter::Node> {
    let mut cursor = node.walk();
    let children: Vec<_> = node
        .children(&mut cursor)
        .filter(|c| c.is_named() && c.kind() != "lifetime")
        .collect();
    children.into_iter()
}

/// Whether a generic / path-qualified type is provably `Eq`. A
/// `scoped_type_identifier` (`crate::Foo`, `std::path::Path`) is treated
/// by its final segment only when it is a known stdlib leaf; otherwise it
/// is an imported/unknown type and not provably `Eq`. A `generic_type`
/// (`Option<u32>`, `HashMap<K, V>`) is provably `Eq` iff its base is a
/// known-`Eq` stdlib container and every type argument is provably `Eq`.
fn generic_container_is_provably_eq(
    ty: tree_sitter::Node,
    source: &[u8],
    index: &FileTypeIndex,
) -> bool {
    if ty.kind() == "scoped_type_identifier" {
        // Path-qualified bare type, e.g. `std::path::Path`. Only a known
        // stdlib leaf is provably `Eq`; any other path is foreign.
        return ty
            .utf8_text(source)
            .ok()
            .and_then(|t| t.rsplit("::").next())
            .is_some_and(|name| EQ_STDLIB_LEAVES.contains(&name));
    }
    // `generic_type`: resolve the base type name and the argument list.
    let Some(base) = ty.child_by_field_name("type") else {
        return false;
    };
    let base_name = match base.kind() {
        "type_identifier" => base.utf8_text(source).ok(),
        // `std::collections::HashMap<..>`: take the final path segment.
        "scoped_type_identifier" => base.utf8_text(source).ok().and_then(|t| t.rsplit("::").next()),
        _ => None,
    };
    let Some(base_name) = base_name else {
        return false;
    };
    if !EQ_STDLIB_CONTAINERS.contains(&base_name) {
        return false;
    }
    let Some(args) = ty.child_by_field_name("type_arguments") else {
        // A container written without args is not something we expect;
        // be conservative.
        return false;
    };
    // Every type argument must itself be provably `Eq`. Non-type
    // arguments (lifetimes, const generics) are skipped.
    let mut cursor = args.walk();
    args.children(&mut cursor)
        .filter(|c| c.is_named() && c.kind() != "lifetime")
        .all(|arg| field_type_is_provably_eq(arg, source, index))
}

/// Whether any field type of the struct/enum forces partial-only equality
/// given the set of known Eq-incapable local type names.
fn type_def_has_eq_incapable_field(
    node: tree_sitter::Node,
    source: &[u8],
    eq_incapable_names: &FxHashSet<String>,
) -> bool {
    field_type_nodes(node)
        .iter()
        .any(|ty| type_node_forces_partial_eq(*ty, source, eq_incapable_names))
}

/// Collects the field-type nodes of a struct/enum definition. Covers
/// named fields (`field_declaration`), tuple fields
/// (`ordered_field_declaration_list`) and enum variant payloads.
fn field_type_nodes(node: tree_sitter::Node) -> Vec<tree_sitter::Node> {
    let mut out = Vec::new();
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        let mut cursor = n.walk();
        for child in n.children(&mut cursor) {
            match child.kind() {
                "field_declaration" => {
                    if let Some(ty) = child.child_by_field_name("type") {
                        out.push(ty);
                    }
                }
                // Tuple-field type: `struct A(f64, Inner)`. The type nodes
                // sit directly inside `ordered_field_declaration_list`,
                // interleaved with visibility/attribute nodes.
                "ordered_field_declaration_list" => {
                    let mut tc = child.walk();
                    for grand in child.children(&mut tc) {
                        if grand.is_named()
                            && grand.kind() != "attribute_item"
                            && grand.kind() != "visibility_modifier"
                        {
                            out.push(grand);
                        }
                    }
                }
                // Descend into containers that hold variants/fields.
                "field_declaration_list" | "enum_variant_list" | "enum_variant" => {
                    stack.push(child);
                }
                _ => {}
            }
        }
    }
    out
}

/// Whether a field-type AST node forces partial-only equality: it
/// contains an `f32` / `f64` `primitive_type` anywhere (arrays, tuples,
/// references, generic arguments) or names a known Eq-incapable local
/// type.
fn type_node_forces_partial_eq(
    ty: tree_sitter::Node,
    source: &[u8],
    eq_incapable_names: &FxHashSet<String>,
) -> bool {
    let mut stack = vec![ty];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "primitive_type" => {
                if let Ok(text) = n.utf8_text(source)
                    && (text == "f32" || text == "f64")
                {
                    return true;
                }
            }
            "type_identifier" => {
                if let Ok(text) = n.utf8_text(source)
                    && eq_incapable_names.contains(text)
                {
                    return true;
                }
            }
            _ => {}
        }
        let mut cursor = n.walk();
        for child in n.children(&mut cursor) {
            stack.push(child);
        }
    }
    false
}

fn root_of(node: tree_sitter::Node) -> tree_sitter::Node {
    let mut root = node;
    while let Some(p) = root.parent() {
        root = p;
    }
    root
}

impl FileTypeIndex {
    /// Builds the index in one walk of the tree under `root`, then computes
    /// the Eq-incapable names by fixpoint. A type is Eq-incapable when it is
    /// itself `PartialEq` without `Eq` (a manual `impl PartialEq`, or a
    /// derived `PartialEq` with no `Eq`), or when any field is a direct
    /// `f32` / `f64` or names another type already known to be Eq-incapable.
    fn build(root: tree_sitter::Node, source: &[u8]) -> Self {
        let mut index = Self::default();
        let mut defs: Vec<(&str, tree_sitter::Node)> = Vec::new();
        let mut cursor = root.walk();
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            match n.kind() {
                "struct_item" | "enum_item" => {
                    if let Some(name) = n
                        .child_by_field_name("name")
                        .and_then(|name_node| name_node.utf8_text(source).ok())
                    {
                        index.local_type_names.insert(name.to_string());
                        defs.push((name, n));
                    }
                }
                "impl_item" => index.record_impl(n, source),
                _ => {}
            }
            for child in n.children(&mut cursor) {
                stack.push(child);
            }
        }
        // Seed: any local type that is `PartialEq` without `Eq` cannot gain
        // `Eq`, so it taints any type that holds it as a field.
        for (name, def) in &defs {
            let traits = index.trait_info(name, &collect_derives(*def, source));
            if traits.has_partial_eq && !traits.has_eq {
                index.eq_incapable_names.insert((*name).to_string());
            }
        }
        loop {
            let mut changed = false;
            for (name, def) in &defs {
                if index.eq_incapable_names.contains(*name) {
                    continue;
                }
                if type_def_has_eq_incapable_field(*def, source, &index.eq_incapable_names) {
                    index.eq_incapable_names.insert((*name).to_string());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        index
    }

    /// Records an `impl PartialEq for T` / `impl Eq for T` block (the trait
    /// matched by its last path segment). Inherent impls and other traits
    /// are ignored.
    fn record_impl(&mut self, impl_node: tree_sitter::Node, source: &[u8]) {
        let (Some(tr), Some(tg)) = (
            impl_node.child_by_field_name("trait"),
            impl_node.child_by_field_name("type"),
        ) else {
            return;
        };
        let trait_text = tr.utf8_text(source).unwrap_or("");
        let bare = trait_text.rsplit("::").next().unwrap_or(trait_text);
        let target_text = tg.utf8_text(source).unwrap_or("");
        match bare {
            "PartialEq" => self.impls.entry(target_text.to_string()).or_default().partial_eq = true,
            "Eq" => self.impls.entry(target_text.to_string()).or_default().eq = true,
            _ => {}
        }
    }

    /// How `PartialEq` / `Eq` are provided for `type_name`, combining its
    /// `derives` with the file's `impl` blocks targeting it.
    fn trait_info(&self, type_name: &str, derives: &[String]) -> TraitInfo {
        let impls = self.impls.get(type_name).copied().unwrap_or_default();
        TraitInfo {
            has_partial_eq: impls.partial_eq || derives.iter().any(|d| d == "PartialEq"),
            has_eq: impls.eq || derives.iter().any(|d| d == "Eq"),
            partial_eq_is_manual: impls.partial_eq,
        }
    }
}

fn collect_derives(node: tree_sitter::Node, source: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    // Outer attributes are siblings *before* the type, attached as
    // `attribute_item` children of the parent declaration list.
    let Some(parent) = node.parent() else {
        return out;
    };
    let mut cursor = parent.walk();
    let children: Vec<_> = parent.children(&mut cursor).collect();
    let Some(idx) = children.iter().position(|c| c.id() == node.id()) else {
        return out;
    };
    // Walk backward through preceding siblings, collecting `#[derive(..)]`
    // entries. A `///` doc comment placed between the derive and the type
    // (`line_comment` / `block_comment`) is interleaved, not a separator:
    // skip it and keep walking so the derive above it is still found. Any
    // other node (a blank-separated unrelated item) genuinely ends the
    // attribute block.
    for i in (0..idx).rev() {
        let c = children[i];
        match c.kind() {
            "attribute_item" => collect_unconditional_derive_traits(c, source, &mut out),
            "line_comment" | "block_comment" => {
                // Interleaved comment — keep walking.
            }
            _ => break,
        }
    }
    out
}

/// Appends the traits of `attribute_item` to `out` when it is an
/// *unconditional* `#[derive(...)]`. `attribute_item > attribute` parses as
/// `seq($._path, optional(arguments: token_tree))`: the attribute's meta-path
/// is its first named child, and only an exact `derive` contributes. A
/// `#[cfg_attr(<cfg>, derive(...))]` is conditional — its nested `derive`
/// applies only when the cfg predicate holds — so its path is `cfg_attr` and
/// it is skipped; the test-only derive it carries is never read as
/// unconditional. Trait names are the `identifier` tokens of the attribute's
/// argument `token_tree` (`derive(PartialEq, Eq)` → `PartialEq`, `Eq`).
fn collect_unconditional_derive_traits(
    attribute_item: tree_sitter::Node,
    source: &[u8],
    out: &mut Vec<String>,
) {
    let mut item_cursor = attribute_item.walk();
    let Some(attribute) = attribute_item
        .children(&mut item_cursor)
        .find(|child| child.kind() == "attribute")
    else {
        return;
    };
    let Some(path) = attribute.named_child(0) else {
        return;
    };
    if path.utf8_text(source) != Ok("derive") {
        return;
    }
    let Some(token_tree) = attribute.child_by_field_name("arguments") else {
        return;
    };
    let mut tree_cursor = token_tree.walk();
    for tok in token_tree.children(&mut tree_cursor) {
        if tok.kind() == "identifier"
            && let Ok(text) = tok.utf8_text(source)
        {
            out.push(text.to_string());
        }
    }
}

/// How `PartialEq` / `Eq` are provided for a type, combining derives
/// with any `impl Trait for TypeName` blocks in the file.
struct TraitInfo {
    has_partial_eq: bool,
    has_eq: bool,
    /// `PartialEq` is provided by a hand-written `impl` block (not a
    /// `#[derive]`). Such equality may be non-reflexive, so `Eq` is not
    /// safely addable.
    partial_eq_is_manual: bool,
}

#[cfg(test)]
impl crate::rules::test_helpers::RunRule for Check {
    fn meta(&self) -> &'static crate::rules::meta::RuleMeta {
        &super::META
    }
    fn execute_with_ctx(
        &self,
        src: &str,
        path: &std::path::Path,
        project: &crate::project::ProjectCtx,
        file: &crate::rules::file_ctx::FileCtx,
    ) -> Vec<crate::diagnostic::Diagnostic> {
        crate::rules::test_helpers::run_ast_check(self, src, path, project, file)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::test_helpers::{
        BINARY_ONLY_CARGO_TOML, LIB_CARGO_TOML, PROC_MACRO_CARGO_TOML,
    };

    /// Run on an absolute path with no `Cargo.toml` and no parent module file on
    /// disk, so neither the manifest guard nor the module-chain walk resolves
    /// against comply's own (binary-only) crate.
    fn run_on(source: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, source, "/nonexistent_cargo_project/src/t.rs")
    }

    /// Run on `dir/src/x.rs` beside the given manifest, so
    /// `nearest_cargo_manifest` resolves the temp crate rather than comply's.
    fn run_on_with_cargo(cargo_toml: &str, source: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule_in_crate(&Check, cargo_toml, source)
    }

    #[test]
    fn flags_struct_with_partial_eq_only() {
        let source = "#[derive(PartialEq)]\npub struct A { x: i32 }";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn allows_pub_type_in_binary_only_crate() {
        // No `[lib]` target and no `src/lib.rs`: nothing outside the crate can
        // hold the type, so the orphan-rule argument has no subject.
        let source = "#[derive(PartialEq)]\npub struct Session { id: u32 }";
        assert!(run_on_with_cargo(BINARY_ONLY_CARGO_TOML, source).is_empty());
    }

    #[test]
    fn allows_pub_type_in_proc_macro_crate() {
        // A `proc-macro = true` crate exports macros only; a consumer can never
        // name this type.
        let source = "#[derive(PartialEq)]\npub struct Field { name: String }";
        assert!(run_on_with_cargo(PROC_MACRO_CARGO_TOML, source).is_empty());
    }

    #[test]
    fn flags_pub_type_in_library_crate() {
        // Negative control: a normal library crate does have consumers, so the
        // manifest guard must not suppress there.
        let source = "#[derive(PartialEq)]\npub struct Api { name: String }";
        assert_eq!(run_on_with_cargo(LIB_CARGO_TOML, source).len(), 1);
    }

    #[test]
    fn allows_struct_in_cfg_test_module() {
        // Issue #3839, verbatim: a `#[cfg(test)]`-gated fixture derives
        // `PartialEq` only so `assert_eq!` works; it never ships, so demanding
        // `Eq` is ceremony.
        let source = "\
#[cfg(test)]
mod tests {
    #[derive(PartialEq, Debug)]
    struct Fixture { x: i32 }
}";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_pub_fixture_in_public_cfg_test_module() {
        // The same shape written `pub` throughout, so neither the visibility of
        // the module nor that of the fixture decides it. The `is_test_code`
        // guard in `visit_node` is what suppresses both this and
        // `allows_struct_in_cfg_test_module`.
        let source = "\
#[cfg(test)]
pub mod tests {
    #[derive(PartialEq, Debug)]
    pub struct Fixture { x: i32 }
}";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_struct_with_both() {
        let source = "#[derive(PartialEq, Eq)]\npub struct A { x: i32 }";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_struct_with_float_field() {
        let source = "#[derive(PartialEq)]\npub struct A { x: f64 }";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn flags_enum_with_partial_eq_only() {
        let source = "#[derive(PartialEq)]\npub enum E { A, B }";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn allows_struct_with_no_eq_at_all() {
        let source = "pub struct A { x: i32 }";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_tuple_struct_with_float() {
        let source = "#[derive(PartialEq)]\npub struct A(f64);";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_struct_with_float_array_field() {
        let source = "#[derive(PartialEq)]\npub struct A { v: [f32; 3] }";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_struct_with_float_tuple_field() {
        let source = "#[derive(PartialEq)]\npub struct A { p: (f64, f64) }";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_struct_wrapping_local_float_newtype() {
        // Issue #1249: a type wrapping a locally-defined float newtype also
        // cannot implement `Eq`.
        let source = "\
struct Inner(f64);
#[derive(PartialEq)]
pub struct A(Inner);";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn does_not_skip_on_identifier_containing_f64_substring() {
        // `config64` is not a float — the type must still be flagged.
        let source = "#[derive(PartialEq)]\npub struct A { config64: i32 }";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn does_not_skip_on_f64_only_in_comment() {
        // A `f64` mention in a doc comment must not silence the rule.
        let source =
            "#[derive(PartialEq)]\npub struct A {\n    /// holds an f64-ish count\n    n: i32,\n}";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn allows_enum_with_manual_partial_eq_impl() {
        // Issue #3911 case 1: a hand-written, non-reflexive `impl PartialEq`
        // (diesel's `Error`) is the author's explicit opt-out — adding `Eq`
        // would lie about reflexivity.
        let source = "\
#[derive(Debug)]
pub enum Error {
    A(i32),
    NotFound,
    Other,
}
impl PartialEq for Error {
    fn eq(&self, other: &Error) -> bool {
        match (self, other) {
            (Error::A(a), Error::A(b)) => a == b,
            (&Error::NotFound, &Error::NotFound) => true,
            _ => false,
        }
    }
}";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_struct_with_manual_partial_eq_impl() {
        let source = "\
pub struct S {
    x: i32,
}
impl PartialEq for S {
    fn eq(&self, other: &S) -> bool {
        self.x == other.x
    }
}";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_type_whose_manual_partial_eq_impl_sits_in_a_nested_module() {
        // The file's `impl` blocks are indexed wherever they sit, not only at
        // the root: this hand-written `PartialEq` is the author's opt-out.
        let source = "\
pub struct S { x: i32 }
mod imp {
    use super::S;
    impl PartialEq for S {
        fn eq(&self, other: &S) -> bool { self.x == other.x }
    }
}";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_type_whose_eq_impl_precedes_the_definition() {
        let source = "\
impl Eq for S {}
#[derive(PartialEq)]
pub struct S { x: i32 }";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn flags_struct_whose_field_type_is_defined_later_in_a_nested_module() {
        // `Inner` is local (defined anywhere in the file) and Eq-capable.
        let source = "\
#[derive(PartialEq)]
pub struct Outer { inner: Inner }
mod m {
    #[derive(PartialEq, Eq)]
    pub struct Inner { x: u8 }
}";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn allows_struct_whose_field_type_is_tainted_through_a_later_definition() {
        // `Mid` holds `Leaf`, whose float makes it Eq-incapable; the fixpoint
        // over the whole-file index taints `Mid` and so exempts `Top`.
        let source = "\
#[derive(PartialEq)]
pub struct Top { mid: Mid }
#[derive(PartialEq, Eq)]
pub struct Mid { leaf: Leaf }
#[derive(PartialEq)]
pub struct Leaf { v: f32 }";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn engine_flags_derived_partial_eq_through_prefilter_and_file_state() {
        let diagnostics = crate::engine::lint_in_memory(
            std::path::Path::new("/nonexistent_cargo_project/src/t.rs"),
            crate::files::Language::Rust,
            "#[derive(PartialEq)]\npub struct S { x: i32 }\n",
            crate::config::default_static_config(),
            None,
        );
        assert!(diagnostics.iter().any(|d| d.rule_id.as_ref() == "rust-partial-eq-without-eq"));
    }

    #[test]
    fn allows_enum_with_field_of_manual_partial_eq_type() {
        // Issue #3911 case 2: diesel's `ConnectionError` derives `PartialEq`
        // but holds an `Error` whose `Eq` is unimplementable, so `#[derive(Eq)]`
        // on `ConnectionError` would be a hard compile error (E0277).
        let source = "\
#[derive(Debug)]
pub enum Error {
    A(i32),
    NotFound,
}
impl PartialEq for Error {
    fn eq(&self, _other: &Error) -> bool {
        false
    }
}
#[derive(Debug, PartialEq)]
pub enum ConnectionError {
    BadConnection(String),
    CouldntSetupConfiguration(Error),
}";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_struct_with_field_of_derived_partial_eq_only_type() {
        // A field whose local type derives `PartialEq` but not `Eq` also
        // makes `#[derive(Eq)]` uncompilable; the right fix is on `Inner`,
        // which the rule still flags directly.
        let source = "\
#[derive(PartialEq)]
pub struct Inner {
    x: i32,
}
#[derive(PartialEq)]
pub struct Outer {
    inner: Inner,
}";
        // Only `Inner` (the directly-fixable derived-PartialEq type) is flagged.
        let diags = run_on(source);
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("`Inner`"));
    }

    #[test]
    fn allows_struct_with_cross_file_imported_field_type() {
        // Issue #3718: `Rewrites` is defined in another file (`use crate::Rewrites`)
        // and transitively holds an `Option<f32>`, so `Outcome` cannot be `Eq`.
        // The field type is unknown to the current file → not provably `Eq`.
        let source = "#[derive(PartialEq)]\npub struct Outcome { options: Rewrites, n: usize }";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_generic_struct_with_cross_file_option_field() {
        // Issue #3718 sibling: `DiffLineStats` is cross-file and `T` is an
        // unbounded generic param — `#[derive(Eq)]` would add a `T: Eq` bound
        // the author omitted, and require `DiffLineStats: Eq` it cannot prove.
        let source = "#[derive(PartialEq)]\npub struct Source<'a, T> { diff: Option<DiffLineStats>, change: &'a T }";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_struct_with_bare_generic_param_field() {
        // A field that is just a generic type parameter is never provably `Eq`.
        let source = "#[derive(PartialEq)]\npub struct W<T> { inner: T }";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn flags_struct_with_stdlib_eq_fields() {
        // `String`, `Vec<u32>` and `bool` are all provably `Eq`, so `Eq` is
        // safely addable and the type must be flagged.
        let source =
            "#[derive(PartialEq)]\npub struct A { name: String, ids: Vec<u32>, flag: bool }";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn flags_struct_with_local_eq_field() {
        // `Inner` is a local type not in the Eq-incapable memo (its only field
        // is `i32`), so it is provably `Eq` and `Outer` must be flagged.
        let source = "struct Inner { x: i32 }\n#[derive(PartialEq)]\npub struct Outer { i: Inner }";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn flags_struct_with_int_array_field() {
        // `[u8; 4]` is provably `Eq` (element `u8` is `Eq`; the length
        // expression is not a type), so the type must be flagged.
        let source = "#[derive(PartialEq)]\npub struct A { v: [u8; 4] }";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn flags_struct_with_eq_tuple_field() {
        // `(u32, bool)` is provably `Eq`, so the type must be flagged.
        let source = "#[derive(PartialEq)]\npub struct A { p: (u32, bool) }";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn allows_fixture_in_cargo_integration_test_dir() {
        // Issue #5420: a `#[derive(PartialEq)]` fixture in a Cargo integration
        // test file (`tests/into.rs`) carries no `#[cfg(test)]` — it is compiled
        // only by Cargo's test harness. It is not API surface, so the rule must
        // stay silent. Two gates now agree here: the central test-dir one
        // (`skip_in_test_dir`, exercised on its own by `run_rule_gated`'s tests)
        // and `is_effectively_pub`'s non-library-target check.
        let source = "#[derive(Debug, PartialEq)]\npub struct Unit;";
        let diags = crate::rules::test_helpers::run_rule_gated(
            &Check,
            source,
            "/nonexistent_cargo_project/tests/into.rs",
        );
        assert!(diags.is_empty());
    }

    #[test]
    fn allows_fixture_in_a_test_module_directory_inside_src() {
        // `src/tests/` is an ordinary module directory, not a Cargo target, so
        // `is_effectively_pub` leaves the type in scope. Only this rule's
        // `skip_in_test_dir` suppresses it, which is what makes this the case
        // that pins that flag.
        let source = "#[derive(Debug, PartialEq)]\npub struct Unit;";
        let diags = crate::rules::test_helpers::run_rule_gated(
            &Check,
            source,
            "/nonexistent_cargo_project/src/tests/fixture.rs",
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn allows_field_type_with_doc_comment_between_derive_and_def() {
        // Issue #6640: a `///` doc comment placed between `#[derive(PartialEq)]`
        // and the type stops the backward sibling walk too early, so the inner
        // type's derive is missed and it is wrongly treated as Eq-capable. Here
        // `GlobPattern` is `PartialEq`-without-`Eq`, so `Vec<GlobPattern>` is not
        // provably `Eq` and the outer struct must NOT be flagged.
        let source = "\
#[derive(PartialEq, Debug)]
/// This doc comment sits between the derive and the type definition.
/// Normally doc comments precede the derive, but this placement is valid Rust.
pub enum GlobPattern {
    Complex(glob::Pattern, Style),
    Simple(HashMap<String, Style>),
}
#[derive(PartialEq, Debug, Default)]
pub struct ExtensionMappings {
    mappings: Vec<GlobPattern>,
}";
        let diags = run_on(source);
        // Neither type is provably `Eq`-capable: `GlobPattern` holds external
        // field types, and `ExtensionMappings` holds `Vec<GlobPattern>`.
        assert!(
            diags.is_empty(),
            "FP: `ExtensionMappings` flagged despite holding Eq-incapable `Vec<GlobPattern>`: {diags:?}"
        );
    }

    #[test]
    fn allows_field_type_with_block_comment_between_derive_and_def() {
        // Same as above with a `/** */` block comment interleaved. `Inner`'s
        // Eq-incapability is provable only via its derived `PartialEq`-without-
        // `Eq` (its field `glob::Pattern` is an external type the rule cannot
        // inspect), so it depends on `collect_derives` walking past the comment.
        let source = "\
#[derive(PartialEq)]
/** block doc between derive and def */
pub struct Inner {
    pat: glob::Pattern,
}
#[derive(PartialEq)]
pub struct Outer {
    inner: Vec<Inner>,
}";
        let diags = run_on(source);
        // Neither type is provably `Eq`-capable: `Inner` holds an external
        // `glob::Pattern`, and `Outer` holds `Vec<Inner>`.
        assert!(
            diags.is_empty(),
            "FP: `Outer` flagged despite holding Eq-incapable `Vec<Inner>`: {diags:?}"
        );
    }

    #[test]
    fn flags_eq_capable_struct_with_doc_comment_between_derive_and_def() {
        // Negative control: an interleaved doc comment must not silence the rule
        // for a genuinely Eq-capable type. `A`'s only field is `i32`, so `Eq` is
        // safely addable and it must still be flagged.
        let source = "\
#[derive(PartialEq)]
/// interleaved doc comment
pub struct A {
    x: i32,
}";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn flags_fixture_in_src_dir() {
        // The same shape in the project's own `src/` is real API surface and
        // must still be flagged through the production gate.
        let source = "#[derive(Debug, PartialEq)]\npub struct Unit;";
        let diags = crate::rules::test_helpers::run_rule_gated(
            &Check,
            source,
            "/nonexistent_cargo_project/src/api.rs",
        );
        assert_eq!(diags.len(), 1);
    }

    #[test]
    fn allows_type_with_cfg_attr_test_only_partial_eq() {
        // Issue #7024 (tauri `InvokeResponseBody`): `PartialEq` is derived only
        // under `#[cfg_attr(test, ...)]`, so it exists in test builds alone. The
        // production type has no `PartialEq`, so demanding `Eq` is wrong — the
        // conditional derive must not be read as unconditional.
        let source = "\
#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub enum InvokeResponseBody {
    Json(String),
    Raw(Vec<u8>),
}";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn flags_unconditional_partial_eq_alongside_test_only_eq() {
        // `PartialEq` is unconditional while `Eq` exists only in test builds, so
        // production code has `PartialEq` without `Eq` — still a defect. The
        // `cfg_attr` derive must not satisfy the `Eq` requirement.
        let source = "#[derive(PartialEq)]\n#[cfg_attr(test, derive(Eq))]\npub struct C;";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn flags_unconditional_partial_eq_unit_struct() {
        // A field-less type with an unconditional `#[derive(PartialEq)]` is still
        // flagged: it is vacuously Eq-capable.
        let source = "#[derive(PartialEq)]\npub struct A;";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn allows_unit_struct_with_unconditional_partial_eq_and_eq() {
        // `#[derive(PartialEq, Eq)]` provides both unconditionally — not flagged.
        let source = "#[derive(PartialEq, Eq)]\npub struct B;";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_prost_message_with_clippy_allow() {
        // Issue #7120: prost emits `#[allow(clippy::derive_partial_eq_without_eq)]`
        // on generated protobuf messages, deliberately opting out of the very lint
        // this rule mirrors. Deferring to that allow avoids double-flagging.
        let source = "\
#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Size {
    #[prost(uint32, tag=\"1\")]
    pub cols: u32,
}";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_any_type_with_clippy_derive_partial_eq_without_eq_allow() {
        // The allow is honored for any hand-written type, not just prost output.
        let source =
            "#[allow(clippy::derive_partial_eq_without_eq)]\n#[derive(PartialEq)]\npub struct Plain;";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn flags_partial_eq_without_eq_when_no_allow() {
        // No `#[allow]` present: the rule's genuine target still fires.
        let source = "#[derive(PartialEq)]\npub struct S { pub x: u32 }";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn flags_partial_eq_without_eq_under_unrelated_allow() {
        // An unrelated `#[allow(dead_code)]` does not suppress this rule — only an
        // allow of `derive_partial_eq_without_eq` (this rule's mirror lint) does.
        let source = "#[allow(dead_code)]\n#[derive(PartialEq)]\npub struct S;";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn allows_crate_private_type_compared_in_production_code() {
        // Issue #8363 case B (starship `src/modules/dotnet.rs:338`): `FileType`
        // is compared with `==` in shipping code, but no downstream crate can
        // name it. If the crate ever needed `Eq` the compiler would demand it,
        // and any author can add it in place — so the omission is unobservable.
        let source = "\
#[derive(PartialEq)]
enum FileType {
    ProjectFile,
    GlobalJson,
}

pub fn pick(kinds: &[FileType]) -> bool {
    kinds.iter().any(|k| *k == FileType::GlobalJson)
}";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn allows_crate_private_type_whose_equality_only_tests_exercise() {
        // Issue #8363 (starship `src/modules/fossil_metrics.rs:56`, verbatim):
        // a production-scope but crate-private struct whose `PartialEq` exists
        // only for `assert_eq!` in the file's inline `#[cfg(test)]` module. The
        // test-context guard does not reach it — the type is declared outside
        // the test module — but the visibility gate does.
        let source = "\
/// Represents the parsed output from a Fossil diff with the -i --numstat option enabled.
#[derive(Debug, PartialEq)]
struct FossilDiff<'a> {
    added: &'a str,
    deleted: &'a str,
}";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn flags_only_the_public_type_in_issue_repro() {
        // Issue #8363 repro `r247/src/lib.rs`: three `PartialEq`-without-`Eq`
        // types, one public. Only `PublicKey` (line 3) is reported.
        let source = "\
/// A — public type: the rule's real subject.
#[derive(Debug, PartialEq)]
pub struct PublicKey {
    pub id: String,
}

/// B — crate-private type, equality used in production code.
#[derive(PartialEq)]
enum FileType {
    ProjectFile,
    GlobalJson,
}

pub fn pick(kinds: &[FileType]) -> bool {
    kinds.iter().any(|k| *k == FileType::GlobalJson)
}

/// C — crate-private type whose `PartialEq` exists only for `assert_eq!`.
#[derive(Debug, PartialEq)]
struct FossilDiff<'a> {
    added: &'a str,
    deleted: &'a str,
}
";
        let diags = crate::rules::test_helpers::run_rule(
            &Check,
            source,
            "/nonexistent_cargo_project/src/lib.rs",
        );
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].line, 3);
        assert!(diags[0].message.contains("`PublicKey`"), "{diags:?}");
    }

    #[test]
    fn flags_public_type_whose_equality_is_only_asserted_in_tests() {
        // Load-bearing negative: on a type a downstream crate CAN name, "who
        // compares it in-crate" is not the question. The orphan rule stops the
        // consumer adding `Eq`, so a test-only in-crate `==` must not suppress.
        let source = "\
#[derive(Debug, PartialEq)]
pub struct Parsed {
    pub n: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        assert_eq!(Parsed { n: 1 }, Parsed { n: 1 });
    }
}";
        let diags = run_on(source);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("`Parsed`"), "{diags:?}");
    }

    #[test]
    fn allows_restricted_visibility_types() {
        // `pub(crate)`, `pub(super)` and `pub(in path)` never escape the crate,
        // so each is out of scope exactly like a bare private type.
        for source in [
            "#[derive(PartialEq)]\npub(crate) struct S { x: i32 }",
            "#[derive(PartialEq)]\npub(super) struct S { x: i32 }",
            "#[derive(PartialEq)]\npub(in crate::a) struct S { x: i32 }",
        ] {
            assert!(run_on(source).is_empty(), "restricted visibility flagged: {source}");
        }
    }

    #[test]
    fn allows_pub_type_in_private_inline_module() {
        // Effective visibility is the product of the item's modifier and every
        // enclosing module's: a `pub` type inside a non-`pub` `mod` is unreachable.
        let source = "mod inner {\n    #[derive(PartialEq)]\n    pub struct S { x: i32 }\n}";
        assert!(run_on(source).is_empty());
    }

    #[test]
    fn flags_pub_type_in_public_inline_module() {
        // Load-bearing negative: a fully-public module chain leaves the type on
        // the crate's public surface, so the gate must not suppress it.
        let source = "pub mod inner {\n    #[derive(PartialEq)]\n    pub struct S { x: i32 }\n}";
        assert_eq!(run_on(source).len(), 1);
    }

    #[test]
    fn allows_pub_type_in_file_declared_by_private_mod() {
        // The enclosing module can be another file: `mod inner;` (non-`pub`) in
        // the crate root confines every `pub` item of `src/inner.rs` to the crate.
        let diags = crate::rules::test_helpers::run_rule_in_split_module(
            &Check,
            ("src/lib.rs", "mod inner;\n"),
            ("src/inner.rs", "#[derive(PartialEq)]\npub struct S { x: i32 }\n"),
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn flags_pub_type_in_file_declared_by_public_mod() {
        // Load-bearing negative for the same wiring: `pub mod inner;` keeps the
        // type reachable, so the identical source must still be flagged.
        let diags = crate::rules::test_helpers::run_rule_in_split_module(
            &Check,
            ("src/lib.rs", "pub mod inner;\n"),
            ("src/inner.rs", "#[derive(PartialEq)]\npub struct S { x: i32 }\n"),
        );
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn flags_pub_type_reexported_out_of_a_private_module_file() {
        // Load-bearing negative, mdBook `CmdPreprocessor`
        // (`crates/mdbook-driver/src/builtin_preprocessors/cmd.rs:14`): the
        // facade shape declares `mod cmd;` privately and re-exports the type
        // with `pub use`, so it IS public API and must still be flagged.
        let diags = crate::rules::test_helpers::run_rule_in_split_module(
            &Check,
            (
                "src/lib.rs",
                "pub use self::cmd::CmdPreprocessor;\nmod cmd;\n",
            ),
            (
                "src/cmd.rs",
                "#[derive(Debug, Clone, PartialEq)]\npub struct CmdPreprocessor { name: String }\n",
            ),
        );
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn flags_pub_type_reexported_out_of_a_private_inline_module() {
        // Load-bearing negative: the facade shape written inline. `mod inner` is
        // private, but `pub use inner::FacadeType;` beside it puts the type on
        // the crate's surface, so a consumer can name it and cannot add `Eq`.
        let source = "\
mod inner {
    #[derive(PartialEq)]
    pub struct FacadeType { pub x: i32 }
}
pub use inner::FacadeType;
";
        let diags = run_on(source);
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn allows_pub_type_in_a_binary_target_of_a_library_crate() {
        // A `src/bin/*.rs` target is its own crate root that nothing links
        // against, so its `pub` types are unreachable even though the package
        // also ships a library.
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("src/bin")).unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), LIB_CARGO_TOML).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "").unwrap();
        let tool = dir.path().join("src/bin/tool.rs");
        let source = "#[derive(PartialEq)]\npub struct Args { n: u32 }\n";
        std::fs::write(&tool, source).unwrap();

        let diags = crate::rules::test_helpers::run_rule(&Check, source, &tool);
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn allows_pub_type_under_a_pub_mod_below_a_private_one() {
        // starship declares `mod modules;` privately in `src/lib.rs` and
        // `pub mod custom;` inside `src/modules/mod.rs`. The inner `pub mod`
        // does not settle reachability — the private `mod modules;` above it
        // does, so the type stays crate-internal.
        let dir = tempfile::TempDir::new().unwrap();
        let modules = dir.path().join("src/modules");
        std::fs::create_dir_all(&modules).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "mod modules;\n").unwrap();
        std::fs::write(modules.join("mod.rs"), "pub mod custom;\n").unwrap();
        let custom = modules.join("custom.rs");
        let source = "#[derive(PartialEq)]\npub struct Custom { id: u32 }\n";
        std::fs::write(&custom, source).unwrap();

        let diags = crate::rules::test_helpers::run_rule(&Check, source, &custom);
        assert!(diags.is_empty(), "{diags:?}");
    }
}
