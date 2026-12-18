//! tanstack-query-prefer-suspense-query backend.
//!
//! Detection pattern:
//!
//!   const { isPending | isLoading, data, … } = useQuery(…);
//!   if (isPending | isLoading) return <Spinner />;
//!
//! When that shape appears inside the same function body as the
//! `useQuery` call, flag it and suggest migrating to
//! `useSuspenseQuery`.
//!
//! We also handle the non-destructured form:
//!
//!   const q = useQuery(…);
//!   if (q.isPending) return null;
//!
//! False-positive guards:
//! - `useInfiniteQuery` is NOT flagged — it has no suspense equivalent
//!   yet (use `useSuspenseInfiniteQuery` exists but semantics differ;
//!   we'd need additional checks).
//! - If the early-return branch ALSO checks `error`/`isError` we still
//!   suggest suspense because Suspense + ErrorBoundary is the canonical
//!   replacement.

use crate::diagnostic::Diagnostic;
use crate::oxc_helpers::{descendants, plain_identifier_name, span_contains};
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{BindingPattern, ChainElement, Expression, IfStatement, Statement};
use oxc_span::GetSpan;

const PENDING_FLAGS: &[&str] = &["isPending", "isLoading"];

/// What the `useQuery` result is bound to.
enum QueryBinding<'s> {
    /// `const { isPending, … } = useQuery()`: the destructured flag keys.
    Flags(Vec<&'s str>),
    /// `const q = useQuery()`: the variable name.
    Object(&'s str),
}

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::VariableDeclarator]
    }

    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["useQuery"])
    }

    fn run<'a>(
        &self,
        node: &oxc_semantic::AstNode<'a>,
        ctx: &CheckCtx,
        semantic: &'a oxc_semantic::Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let AstKind::VariableDeclarator(decl) = node.kind() else {
            return;
        };
        let Some(init) = &decl.init else {
            return;
        };
        let call = match init {
            Expression::CallExpression(call) => call,
            Expression::ChainExpression(chain) => match &chain.expression {
                ChainElement::CallExpression(call) => call,
                _ => return,
            },
            _ => return,
        };
        if call.callee.span().source_text(ctx.source) != "useQuery" {
            return;
        }
        let binding = match &decl.id {
            BindingPattern::ObjectPattern(pattern) => {
                // The key is the property useQuery exposes, whatever local
                // name it is bound to. A computed key never names a flag.
                let flags: Vec<&str> = pattern
                    .properties
                    .iter()
                    .filter(|prop| !prop.computed)
                    .map(|prop| prop.key.span().source_text(ctx.source))
                    .filter(|key| PENDING_FLAGS.contains(key))
                    .collect();
                if flags.is_empty() {
                    return;
                }
                QueryBinding::Flags(flags)
            }
            BindingPattern::BindingIdentifier(id) => {
                QueryBinding::Object(id.span.source_text(ctx.source))
            }
            _ => return,
        };
        let Some(statements) = enclosing_function_statements(node, semantic) else {
            return;
        };
        let guarded = statements.iter().any(|stmt| {
            let Statement::IfStatement(if_stmt) = stmt else {
                return false;
            };
            guard_matches(if_stmt, &binding, semantic, ctx.source)
                && consequent_has_return(if_stmt, semantic)
        });
        if !guarded {
            return;
        }
        diagnostics.push(Diagnostic::error_at_byte_column(
            std::sync::Arc::clone(&ctx.path_arc),
            ctx.source,
            init.span().start,
            super::META.id,
            "`useQuery` with an `if (isPending|isLoading) return …` guard \
             should use `useSuspenseQuery` and a `<Suspense>` boundary — \
             `data` will be guaranteed defined."
                .into(),
        ));
    }
}

/// Top-level statements of the nearest enclosing function's body. An
/// expression-bodied arrow holds a single expression statement, so it never
/// yields a guard.
fn enclosing_function_statements<'a>(
    node: &oxc_semantic::AstNode<'a>,
    semantic: &oxc_semantic::Semantic<'a>,
) -> Option<&'a [Statement<'a>]> {
    let function = semantic.nodes().ancestors(node.id()).find(|ancestor| {
        matches!(ancestor.kind(), AstKind::Function(_) | AstKind::ArrowFunctionExpression(_))
    })?;
    match function.kind() {
        AstKind::Function(function) => function.body.as_ref().map(|b| b.statements.as_slice()),
        AstKind::ArrowFunctionExpression(arrow) => Some(arrow.body.statements.as_slice()),
        _ => None,
    }
}

/// Nodes of the `if` condition, in pre-order.
fn condition_nodes<'s, 'a>(
    if_stmt: &IfStatement<'a>,
    semantic: &'s oxc_semantic::Semantic<'a>,
) -> impl Iterator<Item = &'s oxc_semantic::AstNode<'a>> + 's {
    let test_span = if_stmt.test.span();
    descendants(semantic.nodes(), if_stmt.node_id.get())
        .filter(move |node| span_contains(test_span, node.kind().span()))
}

/// True when the condition names a destructured flag as a plain identifier,
/// or reads `<object>.isPending` / `<object>.isLoading` on the bound variable.
fn guard_matches(
    if_stmt: &IfStatement,
    binding: &QueryBinding,
    semantic: &oxc_semantic::Semantic,
    source: &str,
) -> bool {
    let nodes = semantic.nodes();
    condition_nodes(if_stmt, semantic).any(|node| match binding {
        QueryBinding::Flags(flags) => {
            plain_identifier_name(node, nodes).is_some_and(|name| flags.contains(&name))
        }
        QueryBinding::Object(object) => matches!(
            node.kind(),
            AstKind::StaticMemberExpression(member)
                if member.object.span().source_text(source) == *object
                    && PENDING_FLAGS.contains(&member.property.span.source_text(source))
        ),
    })
}

/// True when the consequent branch holds a `return`, nested functions included.
fn consequent_has_return(if_stmt: &IfStatement, semantic: &oxc_semantic::Semantic) -> bool {
    let consequent_span = if_stmt.consequent.span();
    descendants(semantic.nodes(), if_stmt.node_id.get()).any(|node| {
        matches!(
            node.kind(),
            AstKind::ReturnStatement(ret) if span_contains(consequent_span, ret.span)
        )
    })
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
    fn flags_destructured_is_pending_with_early_return() {
        let diags = run_on(
            "function C() {
                const { isPending, data } = useQuery({ queryKey: ['x'], queryFn: f });
                if (isPending) return null;
                return data;
            }",
        );
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn flags_destructured_is_loading() {
        let diags = run_on(
            "function C() {
                const { isLoading, data } = useQuery({ queryKey: ['x'], queryFn: f });
                if (isLoading) return null;
                return data;
            }",
        );
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn flags_non_destructured_member_access() {
        let diags = run_on(
            "function C() {
                const q = useQuery({ queryKey: ['x'], queryFn: f });
                if (q.isPending) return null;
                return q.data;
            }",
        );
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn flags_renamed_and_defaulted_destructuring() {
        let renamed = run_on(
            "function C() {
                const { isPending: busy = false, data } = useQuery(opts);
                if (!isPending) { log(); return null; }
                return data;
            }",
        );
        assert_eq!(renamed.len(), 1, "{renamed:?}");
        let defaulted = run_on(
            "const C = () => {
                const { isLoading = true } = useQuery(opts);
                if (isLoading && ready) return null;
            };",
        );
        assert_eq!(defaulted.len(), 1, "{defaulted:?}");
    }

    #[test]
    fn ignores_quoted_or_computed_destructured_keys() {
        let diags = run_on(
            "function C() {
                const { 'isPending': a, [isLoading]: b } = useQuery(opts);
                if (isPending || isLoading) return null;
            }",
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn ignores_a_guard_nested_below_the_function_body() {
        let diags = run_on(
            "function C() {
                const q = useQuery(opts);
                { if (q.isPending) return null; }
            }",
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn ignores_a_shorthand_property_naming_the_flag() {
        let diags = run_on(
            "function C() {
                const { isPending } = useQuery(opts);
                if (check({ isPending })) return null;
            }",
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn counts_a_return_inside_a_nested_function_of_the_consequent() {
        let diags = run_on(
            "function C() {
                const q = useQuery(opts);
                if (q?.isLoading) { run(() => { return 1; }); }
            }",
        );
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn ignores_use_query_at_module_scope() {
        assert!(run_on("const q = useQuery(opts);\nif (q.isPending) { throw e; }").is_empty());
    }

    #[test]
    fn allows_use_suspense_query() {
        let diags = run_on(
            "function C() {
                const { data } = useSuspenseQuery({ queryKey: ['x'], queryFn: f });
                return data;
            }",
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn allows_use_query_without_early_return_guard() {
        let diags = run_on(
            "function C() {
                const { isPending, data } = useQuery({ queryKey: ['x'], queryFn: f });
                return isPending ? null : data;
            }",
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn ignores_use_infinite_query() {
        let diags = run_on(
            "function C() {
                const { isPending, data } = useInfiniteQuery({ queryKey: ['x'], queryFn: f });
                if (isPending) return null;
                return data;
            }",
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn allows_use_query_without_pending_destructure() {
        let diags = run_on(
            "function C() {
                const { data } = useQuery({ queryKey: ['x'], queryFn: f });
                return data ?? null;
            }",
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn fires_through_the_engine_with_the_prefilter_active() {
        let diagnostics = crate::rules::test_helpers::engine_diagnostics_of(
            super::super::META.id,
            "function C() {\n  const q = useQuery({ queryKey: ['x'], queryFn: f });\n  \
             if (q.isPending) return null;\n  return q.data;\n}\n",
            "src/c.ts",
        );
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    }
}
