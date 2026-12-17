//! top-level-function OxcCheck backend — flag top-level
//! `const foo = () => {...}` arrow functions.

use crate::diagnostic::{Diagnostic, Severity};
use crate::files::Language;
use crate::oxc_helpers::{CyclomaticComplexity, byte_offset_to_line_col};
use crate::rules::backend::{CheckCtx, OxcCheck};
use oxc_ast::ast::{BindingPattern, Declaration, Expression, Statement};
use std::sync::Arc;

pub struct Check;

impl OxcCheck for Check {
    fn run_on_semantic<'a>(
        &self,
        semantic: &'a oxc_semantic::Semantic<'a>,
        ctx: &CheckCtx,
    ) -> Vec<Diagnostic> {
        let complexity_threshold = ctx.config.threshold("cyclomatic-complexity", "max", ctx.lang);
        // Computed on the first candidate arrow: most files never need it.
        let mut complexity_of = None;
        let mut diagnostics = Vec::new();
        for statement in &semantic.nodes().program().body {
            let decl = match statement {
                Statement::VariableDeclaration(decl) => decl,
                Statement::ExportNamedDeclaration(export) => match &export.declaration {
                    Some(Declaration::VariableDeclaration(decl)) => decl,
                    _ => continue,
                },
                _ => continue,
            };
            for declarator in &decl.declarations {
                let Some(Expression::ArrowFunctionExpression(arrow)) = &declarator.init else {
                    continue;
                };

                // An explicit type annotation on the binding (`const fn: T = () => …`)
                // cannot be carried by a function declaration — there is no
                // `function fn: T(...)` syntax — so converting would drop the type.
                // Leave the arrow form alone.
                if declarator.type_annotation.is_some() {
                    continue;
                }

                // An arrow complex enough to exceed the cyclomatic-complexity
                // threshold is already a complexity concern; nudging it to a
                // declaration is noise, and the conversion would additionally
                // expose it to `cognitive-complexity`. Leave it alone. (#596)
                let complexity = complexity_of
                    .get_or_insert_with(|| CyclomaticComplexity::of_file(semantic))
                    .of(arrow.node_id.get());
                if complexity > complexity_threshold {
                    continue;
                }

                let name = match &declarator.id {
                    BindingPattern::BindingIdentifier(id) => id.name.as_str(),
                    _ => "<unknown>",
                };

                // PascalCase in a JSX/TSX file = React component convention; the
                // arrow is intentional (avoids hoisting that breaks hook ordering).
                if ctx.lang == Language::Tsx && name.starts_with(|c: char| c.is_uppercase()) {
                    continue;
                }

                let (line, column) =
                    byte_offset_to_line_col(ctx.source, declarator.span.start as usize);
                diagnostics.push(Diagnostic {
                    path: Arc::clone(&ctx.path_arc),
                    line,
                    column,
                    rule_id: super::META.id.into(),
                    message: format!(
                        "Top-level `const {name} = () => ...` — prefer `function {name}(...) {{ ... }}` \
                         for a named binding, hoisting, and better stack traces."
                    ),
                    severity: Severity::Error,
                    span: None,
                });
            }
        }
        diagnostics
    }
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
    

    #[test]
    fn flags_simple_top_level_arrow() {
        assert_eq!(crate::rules::test_helpers::run_rule(&Check, "const greet = (n: string) => `hi ${n}`;", "t.ts").len(), 1);
    }

    #[test]
    fn no_fp_high_complexity_arrow_issue_596() {
        // A module-scope dispatch arrow whose cyclomatic complexity exceeds the
        // cyclomatic-complexity threshold (15): converting it to a declaration
        // would only trade this nudge for a worse cognitive-complexity hit.
        let mut body = String::from("const dispatch = (code: string) => {\n");
        for c in 'a'..='t' {
            body.push_str(&format!("  if (code === '{c}') return '{c}';\n"));
        }
        body.push_str("  return 'default';\n};\n");
        let diags = crate::rules::test_helpers::run_rule(&Check, &body, "t.ts");
        assert!(diags.is_empty(), "high-complexity arrow should not flag, got {diags:#?}");
    }

    #[test]
    fn nested_function_branches_do_not_exempt_arrow() {
        // The 20 branches belong to the inner function, not the arrow.
        let mut body = String::from("export const wrap = (code: string) => {\n  function inner() {\n");
        for c in 'a'..='t' {
            body.push_str(&format!("    if (code === '{c}') return '{c}';\n"));
        }
        body.push_str("    return 'default';\n  }\n  return inner;\n};\n");
        let diags = crate::rules::test_helpers::run_rule(&Check, &body, "t.ts");
        assert_eq!(diags.len(), 1, "{diags:#?}");
    }

    #[test]
    fn non_top_level_arrow_not_flagged() {
        let src = "function host() {\n  const inner = () => 1;\n  return inner;\n}\nnamespace N {\n  export const g = () => 2;\n}\n";
        assert!(crate::rules::test_helpers::run_rule(&Check, src, "t.ts").is_empty());
    }

    // React component exemption in .tsx/.jsx files (issue #792)

    #[test]
    fn no_fp_react_component_no_props_tsx() {
        let diags = crate::rules::test_helpers::run_rule(&Check, "const App = () => 42;", "t.tsx");
        assert!(diags.is_empty(), "PascalCase arrow in .tsx should not flag (React component), got {diags:#?}");
    }

    #[test]
    fn no_fp_react_component_with_props_tsx() {
        let diags = crate::rules::test_helpers::run_rule(&Check, "const MyComponent = (props: Props) => props.name;", "t.tsx");
        assert!(diags.is_empty(), "PascalCase arrow with props in .tsx should not flag, got {diags:#?}");
    }

    #[test]
    fn still_flags_camelcase_arrow_in_tsx() {
        let diags = crate::rules::test_helpers::run_rule(&Check, "const parseData = (input: string) => input;", "t.tsx");
        assert_eq!(diags.len(), 1, "camelCase utility arrow in .tsx should still flag");
    }

    #[test]
    fn still_flags_pascalcase_arrow_in_ts() {
        let diags = crate::rules::test_helpers::run_rule(&Check, "const MyHelper = (x: number) => x + 1;", "t.ts");
        assert_eq!(diags.len(), 1, "PascalCase arrow in .ts should still flag (no JSX)");
    }

    #[test]
    fn no_fp_react_component_in_jsx() {
        let diags = crate::rules::test_helpers::run_rule(&Check, "const Button = () => 42;", "t.jsx");
        assert!(diags.is_empty(), "PascalCase arrow in .jsx should not flag, got {diags:#?}");
    }

    // Typed arrow exemption (issue #1911): a `const fn: T = () => {}` cannot be
    // rewritten as a function declaration without losing the type annotation.

    #[test]
    fn no_fp_typed_arrow_issue_1911() {
        let src = "const ordinalNumber: LocalizeFn<number> = (dirtyNumber, _options) => {\n  const number = Number(dirtyNumber);\n  return number + \".\";\n};";
        let diags = crate::rules::test_helpers::run_rule(&Check, src, "t.ts");
        assert!(diags.is_empty(), "typed top-level arrow should not flag, got {diags:#?}");
    }

    #[test]
    fn still_flags_untyped_arrow() {
        let diags =
            crate::rules::test_helpers::run_rule(&Check, "const ordinalNumber = (n: number) => n + 1;", "t.ts");
        assert_eq!(diags.len(), 1, "untyped top-level arrow should still flag");
    }

    #[test]
    fn no_fp_indexed_access_typed_arrow_issue_1179() {
        // An exported async arrow whose binding carries an indexed-access type
        // annotation (`Config["onInit"]`): the annotation supplies contextual
        // typing a `function` declaration cannot reproduce. (#1179)
        let src = "export const seed: Config[\"onInit\"] = async (payload) => {\n  return payload;\n};";
        let diags = crate::rules::test_helpers::run_rule(&Check, src, "t.ts");
        assert!(diags.is_empty(), "indexed-access typed top-level arrow should not flag, got {diags:#?}");
    }

    #[test]
    fn still_flags_untyped_const_arrow_no_annotation() {
        let diags = crate::rules::test_helpers::run_rule(&Check, "const fn = () => {};", "t.ts");
        assert_eq!(diags.len(), 1, "untyped top-level const arrow with no annotation should still flag");
    }
}
