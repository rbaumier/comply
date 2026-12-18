//! tanstack-query-key-includes-params backend.
//!
//! Detection: on every plain `queryFn: …` property that lives
//! inside a query-hook / `queryOptions` call, collect the identifiers
//! referenced in the function body that are NOT bound by the function's
//! own parameter list and NOT well-known globals. Every such identifier
//! must also appear as an identifier anywhere inside the sibling
//! `queryKey` array — otherwise queries silently share cache slots.
//!
//! Heuristic limits (pragmatic, not a full scope resolver):
//! - We only look at the immediate queryFn function (arrow / function
//!   expression). Deeper nested closures still have their identifiers
//!   collected.
//! - We treat object-property keys (`obj.foo`) as NOT a reference to a
//!   free variable `foo` — only the object root counts.
//! - Built-in globals (fetch, console, Math, JSON, window, document,
//!   Promise, Object, Array, Number, String, Boolean, undefined, null,
//!   this, globalThis, localStorage, sessionStorage) are ignored.
//! - Identifiers that start with an uppercase letter (components, types,
//!   enums, imported API clients) are ignored: they're typically stable
//!   module-scope bindings, not request parameters.
//!
//! The scan is syntactic, not scope-based: an identifier counts when
//! [`plain_identifier_name`] names it, a parameter is bound only by name, and
//! a few positions are skipped (see [`free_references`]).

use crate::diagnostic::Diagnostic;
use crate::oxc_helpers::{
    descendants, is_loop_head_declarator, plain_identifier_name, plain_object_property,
    span_contains,
};
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{
    Expression, FunctionType, ObjectExpression, ObjectPropertyKind, TSModuleReference,
};
use oxc_semantic::{AstNode, AstNodes, NodeId};
use oxc_span::{GetSpan, Span};
use rustc_hash::FxHashSet;
use std::collections::BTreeSet;

const QUERY_HOOKS: &[&str] = &[
    "useQuery",
    "useSuspenseQuery",
    "useInfiniteQuery",
    "useSuspenseInfiniteQuery",
    "useQueries",
    "queryOptions",
    "infiniteQueryOptions",
];

const IGNORED_GLOBALS: &[&str] = &[
    "fetch",
    "console",
    "Math",
    "JSON",
    "window",
    "document",
    "Promise",
    "Object",
    "Array",
    "Number",
    "String",
    "Boolean",
    "Date",
    "Error",
    "Symbol",
    "Map",
    "Set",
    "WeakMap",
    "WeakSet",
    "RegExp",
    "undefined",
    "null",
    "true",
    "false",
    "this",
    "globalThis",
    "localStorage",
    "sessionStorage",
    "URL",
    "URLSearchParams",
    "FormData",
    "Headers",
    "Request",
    "Response",
    "AbortController",
    "AbortSignal",
    "parseInt",
    "parseFloat",
    "isNaN",
    "isFinite",
    "NaN",
    "Infinity",
];

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::ObjectProperty]
    }

    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["queryFn"])
    }

    fn run<'a>(
        &self,
        node: &AstNode<'a>,
        ctx: &CheckCtx,
        semantic: &'a oxc_semantic::Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let Some(prop) = plain_object_property(node.kind()) else {
            return;
        };
        if unquote(prop.key.span().source_text(ctx.source)) != "queryFn" {
            return;
        }
        let nodes = semantic.nodes();
        if !inside_query_hook(node, nodes, ctx.source) {
            return;
        }
        // Only a function value has a body to analyze; a bare identifier
        // referencing a factory is skipped.
        let (params_id, body_id) = match &prop.value {
            Expression::ArrowFunctionExpression(arrow) => {
                (arrow.params.node_id.get(), arrow.body.node_id.get())
            }
            Expression::FunctionExpression(function) => {
                let Some(body) = &function.body else {
                    return;
                };
                (function.params.node_id.get(), body.node_id.get())
            }
            _ => return,
        };

        let mut bound: FxHashSet<&str> = binding_names(nodes, params_id, None).collect();
        bound.extend(local_declarations(nodes, body_id));
        let candidates: BTreeSet<&str> = free_references(nodes, body_id, ctx.source)
            .filter(|name| {
                !bound.contains(name)
                    && !IGNORED_GLOBALS.contains(name)
                    // PascalCase: imported types, classes, API clients.
                    && !name.chars().next().is_some_and(char::is_uppercase)
            })
            .collect();
        if candidates.is_empty() {
            return;
        }
        // Module-level imports and declarations are stable across every call
        // of the queryFn — they can't cause cache-key collisions. Common
        // shape: `import { api } from "./client"; useQuery({ queryFn: () =>
        // api.foo() })`.
        let module_bindings = module_scope_bindings(nodes);
        let needed: Vec<&str> =
            candidates.into_iter().filter(|name| !module_bindings.contains(name)).collect();
        if needed.is_empty() {
            return;
        }

        let AstKind::ObjectExpression(object) = nodes.parent_kind(node.id()) else {
            return;
        };
        // If there's no queryKey at all, another rule (tanstack-query-array-key)
        // covers that — don't pile on.
        let Some(key_idents) = query_key_identifiers(object, nodes, ctx.source) else {
            return;
        };
        let missing: Vec<String> = needed
            .into_iter()
            .filter(|name| !key_idents.contains(name))
            .map(|name| format!("`{name}`"))
            .collect();
        if missing.is_empty() {
            return;
        }
        let list = missing.join(", ");
        diagnostics.push(Diagnostic::error_at_byte_column(
            std::sync::Arc::clone(&ctx.path_arc),
            ctx.source,
            prop.value.span().start,
            super::META.id,
            format!(
                "`queryFn` references {list} but `queryKey` does not include it — \
                 different values will collide on the same cache slot. Add the \
                 identifier(s) to the `queryKey` array."
            ),
        ));
    }
}

/// Strip surrounding quote characters from an object-property key's text.
fn unquote(key: &str) -> &str {
    key.trim_matches(|c| c == '"' || c == '\'')
}

/// True when `node` is inside a call to a known query hook or `queryOptions`
/// factory, called by bare name or as the last member (`tsq.useQuery`).
fn inside_query_hook(node: &AstNode, nodes: &AstNodes, source: &str) -> bool {
    nodes.ancestors(node.id()).any(|ancestor| {
        let AstKind::CallExpression(call) = ancestor.kind() else {
            return false;
        };
        let callee_name = match &call.callee {
            Expression::Identifier(id) => id.span.source_text(source),
            Expression::StaticMemberExpression(member) => member.property.span.source_text(source),
            _ => return false,
        };
        QUERY_HOOKS.contains(&callee_name)
    })
}

/// Names bound by the patterns under `root` (restricted to `within` when
/// given): plain identifiers, shorthand pattern properties (`{ a }`,
/// `{ a = 1 }`), and every identifier of a default value.
fn binding_names<'s, 'a>(
    nodes: &'s AstNodes<'a>,
    root: NodeId,
    within: Option<Span>,
) -> impl Iterator<Item = &'a str> + 's {
    descendants(nodes, root)
        .filter(move |node| within.is_none_or(|span| span_contains(span, node.kind().span())))
        .filter_map(move |node| {
            plain_identifier_name(node, nodes).or_else(|| shorthand_pattern_name(node, nodes))
        })
}

/// Name bound by a shorthand pattern property: `a` in `const { a } = o`,
/// `const { a = 1 } = o` or `({ a } = o)`.
fn shorthand_pattern_name<'a>(node: &AstNode<'a>, nodes: &AstNodes<'a>) -> Option<&'a str> {
    match node.kind() {
        AstKind::BindingIdentifier(id) => {
            let mut parent_id = nodes.parent_id(node.id());
            if matches!(nodes.kind(parent_id), AstKind::AssignmentPattern(_)) {
                parent_id = nodes.parent_id(parent_id);
            }
            let is_shorthand =
                matches!(nodes.kind(parent_id), AstKind::BindingProperty(prop) if prop.shorthand);
            is_shorthand.then(|| id.name.as_str())
        }
        AstKind::IdentifierReference(reference) => matches!(
            nodes.parent_kind(node.id()),
            AstKind::AssignmentTargetPropertyIdentifier(_)
        )
        .then(|| reference.name.as_str()),
        _ => None,
    }
}

/// Names declared inside the function body, nested functions included:
/// `const`/`let`/`var` patterns, function declarations and non-abstract
/// class declarations. A `for…of` / `for…in` loop variable is not one.
fn local_declarations<'a>(nodes: &AstNodes<'a>, body_id: NodeId) -> Vec<&'a str> {
    let mut names = Vec::new();
    for node in descendants(nodes, body_id) {
        match node.kind() {
            AstKind::VariableDeclarator(decl) if !is_loop_head_declarator(nodes, node.id()) => {
                names.extend(binding_names(nodes, node.id(), Some(decl.id.span())));
            }
            AstKind::Function(function) if function.r#type == FunctionType::FunctionDeclaration => {
                names.extend(function.id.as_ref().map(|id| id.name.as_str()));
            }
            AstKind::Class(class) if class.is_declaration() && !class.r#abstract => {
                names.extend(class.id.as_ref().map(|id| id.name.as_str()));
            }
            _ => {}
        }
    }
    names
}

/// Identifiers of the function body that read as references, in order. A
/// callee called by bare name is skipped (`fetchUser(userId)` should flag only
/// `userId`; imported functions don't vary per render), and so are a
/// tagged-template tag, the name and bare default of a parenthesized
/// parameter (`a` and `b` in `(a = b) => …`), and a rest element's name.
/// An unparenthesized arrow parameter (`x => …`) counts.
fn free_references<'s, 'a>(
    nodes: &'s AstNodes<'a>,
    body_id: NodeId,
    source: &'s str,
) -> impl Iterator<Item = &'a str> + 's {
    descendants(nodes, body_id).filter_map(move |node| {
        let name = plain_identifier_name(node, nodes)?;
        (!is_skipped_reference(node, nodes, source)).then_some(name)
    })
}

fn is_skipped_reference(node: &AstNode, nodes: &AstNodes, source: &str) -> bool {
    let span = node.kind().span();
    let parent_id = nodes.parent_id(node.id());
    match nodes.kind(parent_id) {
        AstKind::CallExpression(call) => call.callee.span() == span,
        AstKind::TaggedTemplateExpression(tagged) => tagged.tag.span() == span,
        AstKind::FormalParameter(_) => !is_unparenthesized_arrow_parameter(nodes, parent_id, source),
        AstKind::BindingRestElement(_) | AstKind::AssignmentTargetRest(_) => true,
        _ => false,
    }
}

/// True for the single parameter of `x => …`, written without parentheses.
fn is_unparenthesized_arrow_parameter(nodes: &AstNodes, param_id: NodeId, source: &str) -> bool {
    let params_id = nodes.parent_id(param_id);
    let AstKind::FormalParameters(params) = nodes.kind(params_id) else {
        return false;
    };
    matches!(nodes.parent_kind(params_id), AstKind::ArrowFunctionExpression(_))
        && !params.span.source_text(source).starts_with('(')
}

/// Names bound at the file's module scope: every identifier of an import or
/// `export` statement (an exported function's body included), top-level
/// `const`/`let`/`var` patterns, and top-level function, class, type alias,
/// interface and enum names. Ambient (`declare`) declarations are not
/// bindings. These are stable across every call of the queryFn, so omitting
/// them from queryKey can never produce a collision.
fn module_scope_bindings<'a>(nodes: &AstNodes<'a>) -> FxHashSet<&'a str> {
    let program_id = nodes.program().node_id.get();
    let mut names = FxHashSet::default();
    let statements =
        descendants(nodes, program_id).filter(|node| nodes.parent_id(node.id()) == program_id);
    for statement in statements {
        match statement.kind() {
            AstKind::ImportDeclaration(_)
            | AstKind::ExportNamedDeclaration(_)
            | AstKind::ExportDefaultDeclaration(_)
            | AstKind::ExportAllDeclaration(_)
            | AstKind::TSExportAssignment(_) => {
                names.extend(
                    descendants(nodes, statement.id())
                        .filter_map(|node| plain_identifier_name(node, nodes)),
                );
            }
            AstKind::TSImportEqualsDeclaration(import)
                if matches!(import.module_reference, TSModuleReference::ExternalModuleReference(_)) =>
            {
                names.insert(import.id.name.as_str());
            }
            AstKind::VariableDeclaration(declaration) if !declaration.declare => {
                for decl in &declaration.declarations {
                    names.extend(binding_names(nodes, decl.node_id.get(), Some(decl.id.span())));
                }
            }
            AstKind::Function(function)
                if function.r#type == FunctionType::FunctionDeclaration && !function.declare =>
            {
                names.extend(function.id.as_ref().map(|id| id.name.as_str()));
            }
            AstKind::Class(class) if class.is_declaration() && !class.declare => {
                names.extend(class.id.as_ref().map(|id| id.name.as_str()));
            }
            AstKind::TSTypeAliasDeclaration(alias) if !alias.declare => {
                names.insert(alias.id.name.as_str());
            }
            AstKind::TSInterfaceDeclaration(interface) if !interface.declare => {
                names.insert(interface.id.name.as_str());
            }
            AstKind::TSEnumDeclaration(enumeration) if !enumeration.declare => {
                names.insert(enumeration.id.name.as_str());
            }
            _ => {}
        }
    }
    names
}

/// Every identifier inside the values of the sibling `queryKey` properties,
/// treating each as potentially covering a closure variable (object-property
/// values and template-string interpolations included). `None` when the
/// object has no `queryKey` property.
fn query_key_identifiers<'a>(
    object: &ObjectExpression<'a>,
    nodes: &AstNodes<'a>,
    source: &str,
) -> Option<FxHashSet<&'a str>> {
    let mut saw_query_key = false;
    let mut idents = FxHashSet::default();
    for property in &object.properties {
        let ObjectPropertyKind::ObjectProperty(prop) = property else {
            continue;
        };
        let Some(prop) = plain_object_property(AstKind::ObjectProperty(prop)) else {
            continue;
        };
        if unquote(prop.key.span().source_text(source)) != "queryKey" {
            continue;
        }
        saw_query_key = true;
        let value_span = prop.value.span();
        idents.extend(
            descendants(nodes, prop.node_id.get())
                .filter(|node| span_contains(value_span, node.kind().span()))
                .filter_map(|node| plain_identifier_name(node, nodes)),
        );
    }
    saw_query_key.then_some(idents)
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
        crate::rules::test_helpers::run_oxc_check(self, src, path, project, file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_on(source: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, source, "t.ts")
    }

    #[test]
    fn flags_closure_var_missing_from_key() {
        let diags = run_on("useQuery({ queryKey: ['user'], queryFn: () => fetchUser(userId) });");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("userId"));
    }

    #[test]
    fn allows_closure_var_present_in_key() {
        let diags =
            run_on("useQuery({ queryKey: ['user', userId], queryFn: () => fetchUser(userId) });");
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn flags_only_missing_when_multiple_vars() {
        let diags =
            run_on("useQuery({ queryKey: ['user', userId], queryFn: () => api(userId, filter) });");
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("filter"));
        assert!(!diags[0].message.contains("`userId`"));
    }

    #[test]
    fn ignores_param_references() {
        // queryFn receives a context arg — referencing ctx is not a closure.
        let diags = run_on(
            "useQuery({ queryKey: ['user'], queryFn: ({ signal }) => fetch('/x', { signal }) });",
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn ignores_globals_and_pascal_case() {
        let diags =
            run_on("useQuery({ queryKey: ['x'], queryFn: () => fetch(URL).then(JSON.parse) });");
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn handles_query_options_factory() {
        let diags =
            run_on("queryOptions({ queryKey: ['user'], queryFn: () => fetchUser(userId) });");
        assert_eq!(diags.len(), 1);
    }

    #[test]
    fn ignores_non_query_hooks() {
        let diags = run_on("someOther({ queryKey: ['user'], queryFn: () => fetchUser(userId) });");
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn ignores_module_level_imported_singleton() {
        // Regression for rbaumier/comply#65 — Eden / oRPC / tRPC clients
        // declared as module-level imports are stable singletons.
        let src = r#"
            import { api } from "./client";
            export function usersQueryOptions(query: string) {
                return queryOptions({
                    queryKey: ["users", query],
                    queryFn: async ({ signal }) => api.users.get({ query, fetch: { signal } }),
                });
            }
        "#;
        let diags = run_on(src);
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn ignores_local_const_in_body() {
        let diags = run_on(
            "useQuery({ queryKey: ['user', userId], queryFn: () => { const x = 1; return fetchUser(userId, x); } });",
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn counts_an_unparenthesized_arrow_parameter_as_a_free_reference() {
        let diags = run_on("useQuery({ queryKey: ['u', ids], queryFn: () => ids.map(id => 1) });");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("`id`"), "{diags:?}");
        let parenthesized =
            run_on("useQuery({ queryKey: ['u', ids], queryFn: () => ids.map((id) => 1) });");
        assert!(parenthesized.is_empty(), "{parenthesized:?}");
    }

    #[test]
    fn counts_renamed_destructured_and_loop_bindings_as_free_references() {
        let renamed =
            run_on("useQuery({ queryKey: ['u', list], queryFn: () => list.map(({ a: b }) => b) });");
        assert_eq!(renamed.len(), 1, "{renamed:?}");
        assert!(renamed[0].message.contains("`b`"), "{renamed:?}");
        let loop_var = run_on(
            "useQuery({ queryKey: ['u', ids], queryFn: async () => { \
             for (const id of ids) await f(id); } });",
        );
        assert_eq!(loop_var.len(), 1, "{loop_var:?}");
        assert!(loop_var[0].message.contains("`id`"), "{loop_var:?}");
    }

    #[test]
    fn skips_parameter_defaults_rest_parameters_and_tagged_template_tags() {
        let diags = run_on(
            "useQuery({ queryKey: ['u'], queryFn: () => list.map((a = dflt, ...rest) => \
             tag`x`) });",
        );
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("`list`"), "{diags:?}");
        assert!(!diags[0].message.contains("`dflt`"), "{diags:?}");
        assert!(!diags[0].message.contains("`tag`"), "{diags:?}");
    }

    #[test]
    fn exported_function_bodies_bind_module_names() {
        let src = "export function helper() { const shared = 1; return shared; }\n\
                   useQuery({ queryKey: ['u'], queryFn: () => f(shared) });";
        assert!(run_on(src).is_empty(), "{:?}", run_on(src));
    }

    #[test]
    fn a_local_shadow_does_not_bind_a_module_name() {
        let src = "function helper() { const shared = 1; return shared; }\n\
                   useQuery({ queryKey: ['u'], queryFn: () => f(shared) });";
        assert_eq!(run_on(src).len(), 1, "{:?}", run_on(src));
        let top = "export const shared = 1;\n\
                   useQuery({ queryKey: ['u'], queryFn: () => f(shared) });";
        assert!(run_on(top).is_empty(), "{:?}", run_on(top));
    }

    #[test]
    fn ignores_computed_shorthand_and_method_query_fn() {
        let src = "useQuery({ queryKey: ['u'], ['queryFn']: () => f(a), \
                   queryFn() { return f(b); } });";
        assert!(run_on(src).is_empty(), "{:?}", run_on(src));
    }

    #[test]
    fn template_string_interpolation_in_key_counts() {
        let diags =
            run_on("useQuery({ queryKey: [`user-${userId}`], queryFn: () => fetchUser(userId) });");
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn object_property_in_key_counts() {
        let diags = run_on(
            "useQuery({ queryKey: ['user', { id: userId }], queryFn: () => fetchUser(userId) });",
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn fires_through_the_engine_with_the_prefilter_active() {
        let diagnostics = crate::rules::test_helpers::engine_diagnostics_of(
            super::super::META.id,
            "useQuery({ queryKey: ['user'], queryFn: () => fetchUser(userId) });\n",
            "src/hooks.ts",
        );
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    }
}
