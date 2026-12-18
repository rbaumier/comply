//! Shared helpers for zod rules that gate a Zod-v4-only suggestion on the
//! project's resolved zod version.
//!
//! Top-level format helpers (`z.email()`, `z.url()`, `z.int()`, …) exist only
//! in zod v4. A rule that suggests one must fire only when the nearest
//! `package.json` proves zod resolves to v4 or later; on zod v3 (or an
//! unresolvable version) the suggested API does not exist, so applying it would
//! be a runtime `TypeError`.

use crate::project::PackageJson;
use crate::rules::backend::CheckCtx;
use oxc_ast::ast::{CallExpression, Expression};
use oxc_span::GetSpan;

/// True when the nearest `package.json` proves zod resolves to v4 or later.
///
/// Looks across every dependency section, and — because the zod package itself
/// does not list `zod` as a dependency — falls back to the manifest's own
/// top-level `version` when it is the zod package (`name == "zod"`). When the
/// version cannot be proven >= 4 (no manifest, undeclared, or a range whose
/// smallest major is < 4 such as `^3 || ^4`), this returns `false`.
pub fn zod_is_v4_or_later(ctx: &CheckCtx) -> bool {
    let Some(pkg) = ctx.project.nearest_package_json(ctx.path) else {
        return false;
    };
    zod_version_range(&pkg)
        .and_then(range_min_major)
        .is_some_and(|major| major >= 4)
}

/// The declared zod version range from the nearest manifest: a dependency entry
/// in any section, or the manifest's own `version` when it is the zod package.
fn zod_version_range(pkg: &PackageJson) -> Option<&str> {
    pkg.dependencies
        .get("zod")
        .or_else(|| pkg.dev_dependencies.get("zod"))
        .or_else(|| pkg.peer_dependencies.get("zod"))
        .or_else(|| pkg.optional_dependencies.get("zod"))
        .map(String::as_str)
        .or_else(|| (pkg.name.as_deref() == Some("zod")).then_some(pkg.version.as_deref())?)
}

/// Smallest major version a range can resolve to. Splits on `||`, takes the
/// first numeric run of each alternative as its major, and returns the minimum
/// across alternatives. Returns `None` when no alternative contains a number,
/// so undeterminable ranges (e.g. `latest`, `*`, a workspace/git spec) do not
/// fire. `^3 || ^4` yields `Some(3)`, keeping v3-compatible projects silent.
fn range_min_major(range: &str) -> Option<u32> {
    range.split("||").filter_map(first_numeric_run).min()
}

/// First contiguous run of ASCII digits in `s`, parsed as a `u32`. Skips any
/// leading non-digit prefix (`^`, `~`, `>=`, `v`, whitespace).
fn first_numeric_run(s: &str) -> Option<u32> {
    let start = s.find(|c: char| c.is_ascii_digit())?;
    let end = s[start..]
        .find(|c: char| !c.is_ascii_digit())
        .map_or(s.len(), |offset| start + offset);
    s[start..end].parse().ok()
}

/// `(method, inner_callee)` for a chained call `<inner_callee>().<method>()`,
/// both read from the source text: `z.string().email()` gives
/// `("email", "z.string")`. The member access may be optional (`?.`); a
/// computed (`a['int']`) or private (`a.#int`) member, or a parenthesized or
/// non-null-asserted inner call, gives `None`.
pub fn chained_call_method<'s>(
    call: &CallExpression,
    source: &'s str,
) -> Option<(&'s str, &'s str)> {
    let Expression::StaticMemberExpression(member) = &call.callee else {
        return None;
    };
    let Expression::CallExpression(inner) = &member.object else {
        return None;
    };
    Some((
        member.property.span.source_text(source),
        inner.callee.span().source_text(source),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_min_major_takes_smallest_alternative() {
        assert_eq!(range_min_major("^3 || ^4"), Some(3));
        assert_eq!(range_min_major("^4 || ^3"), Some(3));
        assert_eq!(range_min_major(">=4.0.0"), Some(4));
        assert_eq!(range_min_major("4.1.0"), Some(4));
        assert_eq!(range_min_major("latest"), None);
        assert_eq!(range_min_major("*"), None);
    }

    fn chained(source: &str) -> Option<(String, String)> {
        let allocator = oxc_allocator::Allocator::default();
        let ret = oxc_parser::Parser::new(&allocator, source, oxc_span::SourceType::ts()).parse();
        let oxc_ast::ast::Statement::ExpressionStatement(stmt) = &ret.program.body[0] else {
            panic!("expected an expression statement");
        };
        let call = match &stmt.expression {
            Expression::CallExpression(call) => call,
            Expression::ChainExpression(chain) => match &chain.expression {
                oxc_ast::ast::ChainElement::CallExpression(call) => call,
                _ => return None,
            },
            _ => return None,
        };
        chained_call_method(call, source).map(|(m, c)| (m.to_owned(), c.to_owned()))
    }

    #[test]
    fn chained_call_method_reads_static_and_optional_members_only() {
        let int = Some(("int".to_owned(), "z.number".to_owned()));
        assert_eq!(chained("z.number().int();"), int);
        assert_eq!(chained("z.number()?.int();"), int);
        assert_eq!(chained("(z.number()).int();"), None);
        assert_eq!(chained("z.number()!.int();"), None);
        assert_eq!(chained("z.number()['int']();"), None);
        assert_eq!(chained("z?.number().int();"), Some(("int".to_owned(), "z?.number".to_owned())));
    }
}
