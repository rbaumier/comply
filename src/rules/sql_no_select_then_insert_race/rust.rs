//! sql-no-select-then-insert-race — Rust backend.

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::backend::{AstCheck, CheckCtx};
use crate::rules::rust_helpers::{enclosing_fn, is_test_only};
use crate::rules::sql_helpers::RUST_STRING_KINDS;
use rustc_hash::FxHashMap;
use tree_sitter::Node;

/// Owned snapshot of one SQL-bearing string literal. Stores the text plus the
/// byte range so we can later emit a diagnostic anchored at the same span as
/// `Diagnostic::at_node` would have produced.
struct Collected {
    text: String,
    line: usize,
    column: usize,
    byte_start: usize,
    byte_len: usize,
    /// The start of the enclosing function: one flow of execution.
    scope: usize,
}

impl Collected {
    /// The SQL `text`, run at `node` inside `function`.
    fn at(node: Node, text: String, function: Node) -> Self {
        let pos = node.start_position();
        let range = node.byte_range();
        Self {
            text,
            line: pos.row.saturating_add(1),
            column: pos.column.saturating_add(1),
            byte_start: range.start,
            byte_len: range.len(),
            scope: function.start_byte(),
        }
    }
}

#[derive(Default)]
struct State {
    nodes: Vec<Collected>,
    /// True once the module items joined their citing functions.
    has_cited_module_items: bool,
}

fn is_sql(text: &str) -> bool {
    super::extract_select_from_table(text).is_some()
        || super::extract_insert_into_table(text).is_some()
}

/// A Rust string literal's value, from its source text.
/// A raw literal has no escape. A plain one decodes them.
fn literal_value(kind: &str, raw: &str) -> String {
    let body = raw.trim_start_matches(['b', 'c', 'r']);
    let is_raw = kind == "raw_string_literal";
    let body = if is_raw { body.trim_matches('#') } else { body };
    let body = body
        .strip_prefix('"')
        .and_then(|body| body.strip_suffix('"'))
        .unwrap_or(body);
    if is_raw {
        body.to_owned()
    } else {
        unescape(body)
    }
}

/// Decodes the escapes of a plain literal's body.
/// A line-ending `\` also drops the next line's indent.
fn unescape(body: &str) -> String {
    let mut decoded = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            decoded.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => decoded.push('\n'),
            Some('t') => decoded.push('\t'),
            Some('r') => decoded.push('\r'),
            Some('0') => decoded.push('\0'),
            Some('\n' | '\r') => {
                chars = chars
                    .as_str()
                    .trim_start_matches([' ', '\t', '\n', '\r'])
                    .chars();
            }
            Some('x') => {
                let rest = chars.as_str();
                let end = rest.char_indices().nth(2).map_or(rest.len(), |(at, _)| at);
                decoded.extend(code_point(&rest[..end]));
                chars = rest[end..].chars();
            }
            Some('u') => {
                let rest = chars.as_str();
                let braced = rest.strip_prefix('{').and_then(|rest| rest.split_once('}'));
                if let Some((digits, after)) = braced {
                    decoded.extend(code_point(digits));
                    chars = after.chars();
                }
            }
            Some(escaped) => decoded.push(escaped),
            None => {}
        }
    }
    decoded
}

/// The character `digits` spell in hexadecimal.
fn code_point(digits: &str) -> Option<char> {
    u32::from_str_radix(&digits.replace('_', ""), 16)
        .ok()
        .and_then(char::from_u32)
}

/// The name of the module `const` or `static` holding `literal`.
/// Only a literal that is the whole value counts.
fn module_item_name<'s>(literal: Node, source: &'s str) -> Option<&'s str> {
    let declaration = literal
        .parent()
        .filter(|declaration| matches!(declaration.kind(), "const_item" | "static_item"))?;
    if enclosing_fn(declaration).is_some() {
        return None;
    }
    declaration.child_by_field_name("name")?
        .utf8_text(source.as_bytes())
        .ok()
}

/// Joins each module SQL item to every function citing it.
/// The item then runs where the function names it.
fn cite_module_items(node: Node, ctx: &CheckCtx, nodes: &mut Vec<Collected>) {
    let mut root = node;
    while let Some(parent) = root.parent() {
        root = parent;
    }
    let mut sql_by_name: FxHashMap<String, String> = FxHashMap::default();
    crate::rules::walker::walk_node(root, |literal| {
        if !RUST_STRING_KINDS.contains(&literal.kind()) {
            return;
        }
        let Some(name) = module_item_name(literal, ctx.source) else {
            return;
        };
        let Ok(raw) = literal.utf8_text(ctx.source.as_bytes()) else {
            return;
        };
        let text = literal_value(literal.kind(), raw);
        if is_sql(&text) {
            sql_by_name.insert(name.to_owned(), text);
        }
    });
    crate::rules::walker::walk_node(root, |citation| {
        if citation.kind() != "identifier" {
            return;
        }
        let cited = citation.utf8_text(ctx.source.as_bytes()).ok();
        let Some(text) = cited.and_then(|name| sql_by_name.get(name)) else {
            return;
        };
        let Some(function) = enclosing_fn(citation) else {
            return;
        };
        if !is_test_only(citation, ctx) {
            nodes.push(Collected::at(citation, text.clone(), function));
        }
    });
}

#[derive(Debug)]
pub struct Check;

impl AstCheck for Check {
    fn interested_kinds(&self) -> Option<&'static [&'static str]> {
        Some(RUST_STRING_KINDS)
    }

    fn create_state(&self) -> Option<Box<dyn std::any::Any>> {
        Some(Box::<State>::default())
    }

    fn visit_node(
        &self,
        node: tree_sitter::Node,
        ctx: &CheckCtx,
        state: Option<&mut dyn std::any::Any>,
        _diagnostics: &mut Vec<Diagnostic>,
    ) {
        let Ok(raw) = node.utf8_text(ctx.source.as_bytes()) else {
            return;
        };
        let Some(state) = state.and_then(|s| s.downcast_mut::<State>()) else {
            return;
        };
        let text = literal_value(node.kind(), raw);
        if !is_sql(&text) {
            return;
        }
        let Some(function) = enclosing_fn(node) else {
            let is_first_item = !state.has_cited_module_items
                && module_item_name(node, ctx.source).is_some();
            if is_first_item {
                state.has_cited_module_items = true;
                cite_module_items(node, ctx, &mut state.nodes);
            }
            return;
        };
        // A test hands its literals to independent calls.
        if is_test_only(node, ctx) {
            return;
        }
        state.nodes.push(Collected::at(node, text, function));
    }

    fn finish(
        &self,
        ctx: &CheckCtx,
        state: Option<Box<dyn std::any::Any>>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let Some(state) = state.and_then(|s| s.downcast::<State>().ok()) else {
            return;
        };
        // A citation joins after the literals: order them by position.
        let mut nodes = state.nodes;
        nodes.sort_by_key(|node| node.byte_start);
        let mut reported: Vec<usize> = Vec::new();
        for (i, sel) in nodes.iter().enumerate() {
            let Some(sel_table) = super::extract_select_from_table(&sel.text) else {
                continue;
            };
            for (offset, ins) in nodes[i + 1..].iter().enumerate() {
                let ins_index = i + 1 + offset;
                if ins.scope != sel.scope {
                    continue;
                }
                let Some(ins_table) = super::extract_insert_into_table(&ins.text) else {
                    continue;
                };
                if ins_table != sel_table {
                    continue;
                }
                if super::has_on_conflict(&ins.text) {
                    break;
                }
                if reported.contains(&ins_index) {
                    break;
                }
                reported.push(ins_index);
                diagnostics.push(Diagnostic {
                    path: std::sync::Arc::clone(&ctx.path_arc),
                    line: ins.line,
                    column: ins.column,
                    rule_id: super::META.id.into(),
                    message: format!(
                        "SELECT then INSERT on `{sel_table}` is a TOCTOU race — use `INSERT ... ON CONFLICT`."
                    ),
                    severity: Severity::Error,
                    span: Some((ins.byte_start, ins.byte_len)),
                });
                break;
            }
        }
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
        crate::rules::test_helpers::run_ast_check(self, src, path, project, file)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn run(src: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule(&Check, src, "t.rs")
    }

    #[test]
    fn flags_select_then_insert_same_table() {
        let src = r#"fn f() { let a = "SELECT id FROM user WHERE email = $1"; let b = "INSERT INTO user (email) VALUES ($1)"; }"#;
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn allows_on_conflict() {
        let src = r#"fn f() { let a = "SELECT id FROM user WHERE email = $1"; let b = "INSERT INTO user (email) VALUES ($1) ON CONFLICT (email) DO NOTHING"; }"#;
        assert!(run(src).is_empty());
    }

    #[test]
    fn ignores_select_advisory_lock_without_from_issue_1451() {
        // sqlx-postgres testing/mod.rs: `select pg_advisory_xact_lock(...)` is a
        // lock acquisition, not a data read — no FROM clause, so it cannot be the
        // read half of a SELECT→INSERT race.
        let src = r##"fn setup() {
            conn.execute(r#"select pg_advisory_xact_lock(8318549251334697844);"#);
            query(r#"insert into _sqlx_test.databases(db_name, test_path) values ($1, $2)"#);
        }"##;
        assert!(run(src).is_empty());
    }

    #[test]
    fn ignores_format_placeholder_table_issue_1451() {
        // sqlx-postgres migrate.rs: `{table_name}` is a Rust format! placeholder,
        // a runtime value — not a literal table identifier. The SELECT FROM and
        // INSERT INTO both target the placeholder, so there is nothing to pair.
        let src = r##"fn migrate() {
            let a = AssertSqlSafe(format!(r#"SELECT version FROM {table_name} WHERE success = false ORDER BY version LIMIT 1"#));
            let b = AssertSqlSafe(format!(r#"INSERT INTO {table_name} ( version, description ) VALUES ($1, $2)"#));
        }"##;
        assert!(run(src).is_empty());
    }

    #[test]
    fn does_not_double_report_same_insert_issue_1451() {
        // Two SELECT FROM statements on the same literal table both pair with the
        // first INSERT; the shared INSERT location must be reported only once.
        let src = r#"fn f() {
            let a = "SELECT version FROM users WHERE success = false";
            let b = "SELECT version, checksum FROM users ORDER BY version";
            let c = "INSERT INTO users (version) VALUES ($1)";
        }"#;
        assert_eq!(run(src).len(), 1);
    }

    #[test]
    fn an_insert_select_is_one_atomic_statement() {
        let src = r#"fn copy(db: &Db) {
            db.execute("INSERT INTO pg_depend SELECT * FROM pg_depend WHERE false;");
            db.execute("INSERT INTO pg_depend SELECT * FROM pg_depend WHERE false;");
        }"#;
        assert!(run(src).is_empty());
    }

    #[test]
    fn literals_of_two_assertion_calls_never_run_in_sequence() {
        let src = r#"#[test]
        fn denied() {
            assert_denied("SELECT role_name FROM audit.t;");
            assert_denied("INSERT INTO audit.t (role_name) VALUES ('x');");
        }"#;
        assert!(run(src).is_empty());
    }

    #[test]
    fn two_tables_of_one_schema_are_not_one_table() {
        let src = r#"fn probe(db: &Db) {
            db.query("SELECT role_name FROM information_schema.enabled_roles;");
            db.execute("INSERT INTO information_schema.sql_features (feature_id) VALUES ('x');");
        }"#;
        assert!(run(src).is_empty());
    }

    #[test]
    fn a_select_and_an_insert_in_two_functions_never_run_in_sequence() {
        let src = r#"
            fn read(db: &Db) { db.query("SELECT id FROM users WHERE email = $1"); }
            fn write(db: &Db) { db.execute("INSERT INTO users (email) VALUES ($1)"); }
        "#;
        assert!(run(src).is_empty());
    }

    #[test]
    fn flags_a_check_then_insert_on_one_qualified_table() {
        let src = r#"fn upsert(db: &Db) {
            let row = db.query("SELECT id FROM app.users WHERE email = $1");
            if row.is_none() {
                db.execute("INSERT INTO \"app\".\"users\" (email) VALUES ($1)");
            }
        }"#;
        let found = run(src);
        assert_eq!(found.len(), 1);
        assert!(
            found[0].message.contains("`APP.USERS`"),
            "{}",
            found[0].message
        );
    }

    fn assert_one_race_on_users(src: &str) {
        let found = run(src);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].message.contains("`USERS`"), "{}", found[0].message);
    }

    #[test]
    fn an_escaped_line_break_ends_the_table_name() {
        assert_one_race_on_users(
            r#"fn upsert(db: &Db) {
            db.query("SELECT id FROM users\nWHERE email = $1");
            db.execute("INSERT INTO users (email)\tVALUES ($1)");
        }"#,
        );
        assert_one_race_on_users(
            r#"fn upsert(db: &Db) {
            db.query("SELECT id FROM users\tWHERE email = $1");
            db.execute("INSERT INTO users (email) VALUES ($1)");
        }"#,
        );
    }

    #[test]
    fn a_literal_value_decodes_its_escapes() {
        let plain = "\"a\\nb\\tc\\\"d\\\\e\\\n      f\\x41\\u{42}\"";
        assert_eq!(
            literal_value("string_literal", plain),
            "a\nb\tc\"d\\efAB"
        );
        let raw = "r#\"a\\nb\"#";
        assert_eq!(literal_value("raw_string_literal", raw), "a\\nb");
    }

    #[test]
    fn a_module_const_runs_in_each_function_citing_it() {
        assert_one_race_on_users(
            r#"
            const FIND_USER: &str = "SELECT id FROM users WHERE email = $1";
            fn upsert(db: &Db) {
                if db.query(FIND_USER).is_none() {
                    db.execute("INSERT INTO users (email) VALUES ($1)");
                }
            }"#,
        );
    }

    #[test]
    fn a_module_static_cited_after_its_function_still_joins_it() {
        assert_one_race_on_users(
            r#"
            fn upsert(db: &Db) {
                if db.query("SELECT id FROM users WHERE email = $1").is_none() {
                    db.execute(queries::ADD_USER);
                }
            }
            static ADD_USER: &str = "INSERT INTO users (email) VALUES ($1)";"#,
        );
    }

    #[test]
    fn module_items_cited_by_two_functions_never_run_in_sequence() {
        let src = r#"
            const FIND_USER: &str = "SELECT id FROM users WHERE email = $1";
            const ADD_USER: &str = "INSERT INTO users (email) VALUES ($1)";
            fn read(db: &Db) { db.query(FIND_USER); }
            fn write(db: &Db) { db.execute(ADD_USER); }
        "#;
        assert!(run(src).is_empty());
    }

    #[test]
    fn a_module_list_of_queries_is_data() {
        let src = r#"
            const QUERIES: [&str; 2] = [
                "SELECT id FROM users WHERE email = $1",
                "INSERT INTO users (email) VALUES ($1)",
            ];
            fn audit(db: &Db) { db.log(QUERIES); }
        "#;
        assert!(run(src).is_empty());
    }
}
