//! drizzle-timestamp-with-timezone backend — flag `timestamp('col')`
//! without `{ withTimezone: true }`.
//!
//! Why: bare `timestamp` columns are ambiguous across time zones. When
//! servers, clients, and databases live in different zones, `'2024-01-01
//! 12:00'` can mean three different points in time. `withTimezone: true`
//! stores an absolute instant and eliminates the ambiguity.
//!
//! Scope: PostgreSQL only. `{ withTimezone: true }` is a `pg-core` option;
//! `mysqlTable` / `sqliteTable` timestamps reject it (it is a TypeScript
//! type error there), so a `timestamp(...)` enclosed by one of those table
//! constructors is never flagged.
//!
//! A comment is not an argument: `timestamp('c' /* utc */)` is flagged.

use crate::diagnostic::Diagnostic;
use crate::rules::backend::{AstKind, AstType, CheckCtx, OxcCheck};
use oxc_ast::ast::{Argument, Expression};
use oxc_span::GetSpan;

/// Non-PostgreSQL Drizzle table constructors. Their `timestamp` columns do
/// not accept `{ withTimezone: true }`, so the advice must not fire there.
const NON_PG_TABLE_CTORS: &[&str] = &["mysqlTable", "sqliteTable"];

/// True when an enclosing call is a non-PostgreSQL table constructor
/// (`mysqlTable` / `sqliteTable`, called by bare name).
fn in_non_pg_table(
    node: &oxc_semantic::AstNode,
    semantic: &oxc_semantic::Semantic,
    source: &str,
) -> bool {
    semantic.nodes().ancestors(node.id()).any(|ancestor| {
        matches!(
            ancestor.kind(),
            AstKind::CallExpression(call)
                if matches!(&call.callee, Expression::Identifier(_))
                    && NON_PG_TABLE_CTORS.contains(&call.callee.span().source_text(source))
        )
    })
}

pub struct Check;

impl OxcCheck for Check {
    fn interested_kinds(&self) -> &'static [AstType] {
        &[AstType::CallExpression]
    }

    /// A finding needs the callee text to equal `timestamp`.
    fn prefilter(&self) -> Option<&'static [&'static str]> {
        Some(&["timestamp"])
    }

    fn run<'a>(
        &self,
        node: &oxc_semantic::AstNode<'a>,
        ctx: &CheckCtx,
        semantic: &'a oxc_semantic::Semantic<'a>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let AstKind::CallExpression(call) = node.kind() else {
            return;
        };
        if call.callee.span().source_text(ctx.source) != "timestamp" {
            return;
        }
        // 2+ args: timestamp('col', { withTimezone: true }) — options present.
        // 1 object arg: timestamp({ withTimezone: true }) — options passed
        // directly (Drizzle infers the column name from the JS property key).
        let has_options = call.arguments.len() >= 2
            || matches!(call.arguments.as_slice(), [Argument::ObjectExpression(_)]);
        if has_options {
            return;
        }
        // `withTimezone` is a `pg-core` option; skip `mysqlTable` /
        // `sqliteTable` columns, where it is not a valid Drizzle option.
        if in_non_pg_table(node, semantic, ctx.source) {
            return;
        }
        diagnostics.push(Diagnostic::error_at_byte_column(
            std::sync::Arc::clone(&ctx.path_arc),
            ctx.source,
            call.span.start,
            super::META.id,
            "`timestamp('col')` without `{ withTimezone: true }` \
             — ambiguous across time zones. Always use \
             `timestamp('col', { withTimezone: true })`."
                .into(),
        ));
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

    fn run_on(source: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, source, "t.ts")
    }

    #[test]
    fn flags_bare_timestamp() {
        assert_eq!(run_on("const t = timestamp('created_at');").len(), 1);
    }

    #[test]
    fn flags_timestamp_whose_second_argument_is_a_comment() {
        assert_eq!(run_on("const t = timestamp('c' /* utc */);").len(), 1);
    }

    #[test]
    fn ignores_a_tagged_template() {
        assert!(run_on("const t = timestamp`created_at`;").is_empty());
    }

    #[test]
    fn allows_timestamp_with_options() {
        assert!(run_on("const t = timestamp('created_at', { withTimezone: true });").is_empty());
    }

    #[test]
    fn allows_timestamp_options_without_column_name() {
        assert!(run_on("const t = timestamp({ withTimezone: true });").is_empty());
    }

    #[test]
    fn allows_mysql_table_timestamp() {
        // Issue #3313: `withTimezone` is pg-core-only; a mysqlTable timestamp
        // rejects it, so the advice must not fire here.
        let src = r#"
            import { mysqlTable, timestamp } from "drizzle-orm/mysql-core";
            export const users = mysqlTable("users", {
                createdAt: timestamp("created_at").notNull().defaultNow(),
            });
        "#;
        assert!(run_on(src).is_empty(), "{:?}", run_on(src));
    }

    #[test]
    fn allows_sqlite_table_timestamp() {
        let src = r#"
            import { sqliteTable, timestamp } from "drizzle-orm/sqlite-core";
            export const events = sqliteTable("events", {
                occurredAt: timestamp("occurred_at"),
            });
        "#;
        assert!(run_on(src).is_empty(), "{:?}", run_on(src));
    }

    #[test]
    fn still_flags_pg_table_timestamp_without_timezone() {
        // Guard: the diagnostic must remain active for PostgreSQL tables.
        let src = r#"
            import { pgTable, timestamp } from "drizzle-orm/pg-core";
            export const users = pgTable("users", {
                createdAt: timestamp("created_at"),
            });
        "#;
        assert_eq!(run_on(src).len(), 1, "{:?}", run_on(src));
    }

    #[test]
    fn allows_pg_table_timestamp_with_timezone() {
        // Guard: correct pg usage with the option present is clean.
        let src = r#"
            import { pgTable, timestamp } from "drizzle-orm/pg-core";
            export const users = pgTable("users", {
                createdAt: timestamp("created_at", { withTimezone: true }),
            });
        "#;
        assert!(run_on(src).is_empty(), "{:?}", run_on(src));
    }

    #[test]
    fn fires_through_the_engine_with_the_prefilter_active() {
        let diagnostics = crate::rules::test_helpers::engine_diagnostics_of(
            super::super::META.id,
            "export const users = pgTable('users', { at: timestamp('at') });\n",
            "src/schema.ts",
        );
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    }
}
