//! Picks the files the type-aware sidecar must examine.
//!
//! Each sidecar rule first checks one node kind.
//! A file without that syntax cannot produce the rule's diagnostic.
//! Unchecked files skip `getSourceFile` and its decode, and a program no
//! checked file needs is never opened.
//! In a partial scan, only a type declaration makes an unchanged file a
//! duplicate-type reference.
//!
//! The probe keeps a file whenever oxc could read it unlike tsgo:
//! - a parse error, a panic, an unreadable file or an unknown extension;
//! - `<!--` or `-->`: Annex B comments in scripts, never in tsgo;
//! - a script: it is parsed again as a module, and the masks are OR-ed;
//! - a module with no `import`/`export`: oxc upgraded it on a top-level `await`
//!   or `import.meta`, where tsgo may still read a script.
//!
//! tsgo picks the goal from tsconfig and `package.json`.
//! Either goal alone hides a real `??` (`await /"/; a ?? null; "//"`).

use std::ops::BitOr;
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BinaryExpression, LogicalExpression, TSInterfaceDeclaration, TSTypeAliasDeclaration,
    UnaryExpression,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::SourceType;
use oxc_syntax::operator::{BinaryOperator, LogicalOperator, UnaryOperator};

/// Node kinds a sidecar rule dispatches on, one bit each.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) struct ProbeSyntax(u8);

impl ProbeSyntax {
    const COALESCE: Self = Self(1);
    const IN: Self = Self(1 << 1);
    const TYPEOF: Self = Self(1 << 2);
    const TYPE_DECL: Self = Self(1 << 3);
    const ALL: Self = Self(0b1111);

    fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// Whether this syntax holds an interface or a type alias.
    pub(super) fn declares_type(self) -> bool {
        self.intersects(Self::TYPE_DECL)
    }
}

impl BitOr for ProbeSyntax {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// The syntax the sidecar inspects for `rule_id`.
/// `None` for an id this table does not know.
fn rule_syntax(rule_id: &str) -> Option<ProbeSyntax> {
    match rule_id {
        "no-redundant-nullish-coalescing-null" => Some(ProbeSyntax::COALESCE),
        "ts-no-in-operator" => Some(ProbeSyntax::IN),
        "ts-no-typeof-operator" => Some(ProbeSyntax::TYPEOF),
        "no-duplicate-type-definition" => Some(ProbeSyntax::TYPE_DECL),
        _ => None,
    }
}

/// Reads which syntax a file holds, for the enabled rules.
pub(super) struct Probe {
    /// `None` keeps every file: an enabled rule has no probe entry.
    needed: Option<ProbeSyntax>,
    alloc: Allocator,
}

impl Probe {
    pub(super) fn for_rules(rule_ids: &[&str]) -> Self {
        let needed = rule_ids
            .iter()
            .try_fold(ProbeSyntax::default(), |acc, id| Some(acc | rule_syntax(id)?));
        Self {
            needed,
            alloc: Allocator::default(),
        }
    }

    /// The syntax the file at `path` holds.
    pub(super) fn syntax(&mut self, path: &Path) -> ProbeSyntax {
        let Some((src, source_type)) = read_source(path) else {
            return ProbeSyntax::ALL;
        };
        source_syntax(&src, source_type, &mut self.alloc)
    }

    /// Whether a file holding `syntax` can produce an enabled rule's diagnostic.
    pub(super) fn keeps(&self, syntax: ProbeSyntax) -> bool {
        self.needed.is_none_or(|needed| syntax.intersects(needed))
    }

    /// Whether the file at `path` declares an interface or a type alias.
    /// Both declarations start with their keyword, so a file holding neither
    /// word is not parsed.
    pub(super) fn declares_type(&mut self, path: &Path) -> bool {
        let Some((src, source_type)) = read_source(path) else {
            return true;
        };
        if !src.contains("interface") && !src.contains("type") {
            return false;
        }
        source_syntax(&src, source_type, &mut self.alloc).declares_type()
    }
}

/// The text of `path` and the source type tsgo parses it with.
/// `None` for an unreadable file or an unknown extension.
fn read_source(path: &Path) -> Option<(String, SourceType)> {
    let source_type = SourceType::from_path(path).ok()?;
    // tsgo parses every JS file with JSX allowed.
    let source_type = source_type.with_jsx(source_type.is_javascript());
    let src = std::fs::read_to_string(path).ok()?;
    Some((src, source_type))
}

fn source_syntax(src: &str, source_type: SourceType, alloc: &mut Allocator) -> ProbeSyntax {
    if src.contains("<!--") || src.contains("-->") {
        return ProbeSyntax::ALL;
    }
    let Some((syntax, is_module)) = parse_syntax(src, source_type, alloc) else {
        return ProbeSyntax::ALL;
    };
    if is_module {
        return syntax;
    }
    parse_syntax(src, source_type.with_module(true), alloc)
        .map_or(ProbeSyntax::ALL, |(module_syntax, _)| syntax | module_syntax)
}

/// The syntax found by one parse, and whether it resolved as a module.
/// `None` when the parse failed or panicked.
fn parse_syntax(
    src: &str,
    source_type: SourceType,
    alloc: &mut Allocator,
) -> Option<(ProbeSyntax, bool)> {
    alloc.reset();
    let allocator = &*alloc;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let parsed = Parser::new(allocator, src, source_type).parse();
        if parsed.panicked || !parsed.errors.is_empty() {
            return None;
        }
        let program = &parsed.program;
        let is_module = program.source_type.is_module();
        if source_type.is_unambiguous()
            && is_module
            && !program.body.iter().any(|s| s.is_module_declaration())
        {
            return Some((ProbeSyntax::ALL, true));
        }
        let mut visitor = SyntaxVisitor::default();
        visitor.visit_program(program);
        Some((visitor.syntax, is_module))
    }))
    .ok()
    .flatten()
}

/// Sets a bit per hit and always descends.
/// A hit can nest another rule's syntax: `typeof (x ?? null)`.
#[derive(Default)]
struct SyntaxVisitor {
    syntax: ProbeSyntax,
}

impl<'a> Visit<'a> for SyntaxVisitor {
    fn visit_logical_expression(&mut self, it: &LogicalExpression<'a>) {
        if it.operator == LogicalOperator::Coalesce {
            self.syntax = self.syntax | ProbeSyntax::COALESCE;
        }
        walk::walk_logical_expression(self, it);
    }

    fn visit_binary_expression(&mut self, it: &BinaryExpression<'a>) {
        if it.operator == BinaryOperator::In {
            self.syntax = self.syntax | ProbeSyntax::IN;
        }
        walk::walk_binary_expression(self, it);
    }

    fn visit_unary_expression(&mut self, it: &UnaryExpression<'a>) {
        if it.operator == UnaryOperator::Typeof {
            self.syntax = self.syntax | ProbeSyntax::TYPEOF;
        }
        walk::walk_unary_expression(self, it);
    }

    fn visit_ts_interface_declaration(&mut self, it: &TSInterfaceDeclaration<'a>) {
        self.syntax = self.syntax | ProbeSyntax::TYPE_DECL;
        walk::walk_ts_interface_declaration(self, it);
    }

    fn visit_ts_type_alias_declaration(&mut self, it: &TSTypeAliasDeclaration<'a>) {
        self.syntax = self.syntax | ProbeSyntax::TYPE_DECL;
        walk::walk_ts_type_alias_declaration(self, it);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: ProbeSyntax = ProbeSyntax(0);
    const COALESCE: ProbeSyntax = ProbeSyntax::COALESCE;
    const IN: ProbeSyntax = ProbeSyntax::IN;
    const TYPEOF: ProbeSyntax = ProbeSyntax::TYPEOF;
    const TYPE_DECL: ProbeSyntax = ProbeSyntax::TYPE_DECL;
    const ALL: ProbeSyntax = ProbeSyntax::ALL;

    /// The probe's syntax for `src`, typed by the extension of `file_name`.
    fn syntax(file_name: &str, src: &str) -> ProbeSyntax {
        let source_type = SourceType::from_path(file_name).unwrap();
        let source_type = source_type.with_jsx(source_type.is_javascript());
        source_syntax(src, source_type, &mut Allocator::default())
    }

    fn ts(src: &str) -> ProbeSyntax {
        syntax("a.ts", src)
    }

    #[test]
    fn coalesce_is_found_whatever_the_right_operand() {
        assert_eq!(ts("export const a = x ?? null;"), COALESCE);
        assert_eq!(ts("export const a = x ?? y;"), COALESCE);
    }

    #[test]
    fn in_operator_is_found_but_not_for_in_nor_private_brand_checks() {
        assert_eq!(ts(r#"export const a = "k" in o;"#), IN);
        assert_eq!(ts("for (const k in o) {}\nexport {};"), NONE);
        assert_eq!(
            ts("export class C { #f = 1; static is(o: object) { return #f in o; } }"),
            NONE
        );
    }

    #[test]
    fn typeof_is_found_only_in_value_position() {
        assert_eq!(ts(r#"export const a = typeof x === "s";"#), TYPEOF);
        assert_eq!(ts("declare const b: number;\nexport let a: typeof b;"), NONE);
    }

    #[test]
    fn type_declarations_are_found_at_any_depth() {
        assert_eq!(ts("export interface A {}"), TYPE_DECL);
        assert_eq!(ts("export type A = { a: string };"), TYPE_DECL);
        assert_eq!(ts("declare global { interface W {} }\nexport {};"), TYPE_DECL);
    }

    #[test]
    fn keywords_in_comments_strings_templates_and_regexes_are_ignored() {
        assert_eq!(
            ts("export const r = /\"/; // a ?? b in typeof interface\n\
                export const s = \"a ?? b in typeof\";\n\
                export const t = `type T = a ?? b`;\n\
                export const u = /a ?? b/;"),
            NONE
        );
    }

    #[test]
    fn nested_hits_set_every_bit() {
        assert_eq!(ts("export const a = typeof (x ?? null);"), TYPEOF | COALESCE);
        assert_eq!(ts(r#"export const a = "k" in (y ?? null);"#), IN | COALESCE);
        assert_eq!(ts("export const a = (b ?? null) in c;"), IN | COALESCE);
        for src in [
            r#"export interface I { [k ?? "a"]: string }"#,
            r#"export type T = { [k ?? "a"]: string };"#,
        ] {
            let found = ts(src);
            assert!(found.intersects(COALESCE), "{src}: {found:?}");
            assert!(found.intersects(TYPE_DECL), "{src}: {found:?}");
        }
    }

    #[test]
    fn html_like_comments_keep_the_file() {
        assert_eq!(ts("x <!-- (a ?? null);"), ALL);
        assert_eq!(ts("x\n--> (a ?? null);"), ALL);
    }

    // In a script, `await` is an identifier and `/` divides.
    // tsgo then sees the `??` as code.
    #[test]
    fn script_goal_await_division_keeps_the_coalesce() {
        assert!(ts("declare let await: number;\nawait / 1; a ?? null; /").intersects(COALESCE));
        assert!(ts("declare let a: any, g: any;\nawait /a ?? null/g;").intersects(COALESCE));
    }

    // In a tsgo module, `/"/` is a regex and the `??` is code.
    // `moduleDetection: force` makes any file a module.
    #[test]
    fn module_goal_regex_keeps_the_coalesce() {
        let src = "declare let a: string | null;\nawait /\"/; a ?? null; \"//\";";
        assert!(syntax("a.ts", src).intersects(COALESCE));
        assert!(syntax("a.cts", src).intersects(COALESCE));
        assert!(syntax("a.ts", &format!("export {{}};\n{src}")).intersects(COALESCE));
    }

    // oxc reads a top-level `await` as module syntax; tsgo keeps a script.
    // In that script, `await / 1 + (a ?? null) /g` divides and the `??` is code.
    #[test]
    fn top_level_await_upgrade_keeps_the_script_reading() {
        let src = "declare let a: string | null;\ndeclare let g: number;\n\
                   declare let b: Promise<number>;\nawait b;\nawait / 1 + (a ?? null) /g;\n";
        assert!(syntax("a.ts", src).intersects(COALESCE));
    }

    #[test]
    fn a_syntax_error_keeps_the_file() {
        assert_eq!(ts("export const = ;"), ALL);
    }

    #[test]
    fn an_unreadable_or_unknown_file_keeps_the_file() {
        let mut probe = Probe::for_rules(&[]);
        assert_eq!(probe.syntax(Path::new("/nonexistent/a.ts")), ALL);
        assert_eq!(probe.syntax(Path::new("/nonexistent/a.txt")), ALL);
        assert!(probe.declares_type(Path::new("/nonexistent/a.ts")));
    }

    #[test]
    fn javascript_family_files_parse_like_tsgo() {
        assert_eq!(
            syntax("a.js", "export const B = (p) => <div>{typeof p.x}</div>;"),
            TYPEOF
        );
        assert_eq!(syntax("a.mts", "export const f = <T,>(x: T) => x ?? null;"), COALESCE);
        assert_eq!(syntax("a.cts", r#"const a = "k" in o;"#), IN);
    }

    #[test]
    fn every_sidecar_rule_has_a_probe_entry() {
        for meta in crate::rules::collect_type_aware_bindings() {
            assert!(rule_syntax(meta.id).is_some(), "{} has no probe entry", meta.id);
        }
    }

    #[test]
    fn an_unknown_enabled_rule_disables_filtering() {
        let probe = Probe::for_rules(&["ts-no-in-operator", "a-future-sidecar-rule"]);
        assert_eq!(probe.needed, None);
        assert!(probe.keeps(NONE));
    }

    #[test]
    fn the_filter_matches_each_enabled_rule_alone() {
        let nullish = Probe::for_rules(&["no-redundant-nullish-coalescing-null"]);
        assert!(nullish.keeps(ts("export const a = typeof (x ?? null);")));
        let typeof_only = Probe::for_rules(&["ts-no-typeof-operator"]);
        assert!(!typeof_only.keeps(ts(r#"export const a = "k" in o;"#)));
    }
}
