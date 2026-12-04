//! String-literal rules spare fixtures in test-only Rust code.
//!
//! Each row is the rule's own failing example.
//! Shipped code is flagged; a `#[cfg(test)]` module is not.

use crate::rules::test_helpers::run_rule_by_id;

const SRC_PATH: &str = "/app/src/repo.rs";
const MIGRATION_PATH: &str = "/app/migrations/001.rs";

struct Case {
    rule: &'static str,
    path: &'static str,
    /// Items that stay at file level, outside the test module.
    header: &'static str,
    body: &'static str,
}

const fn case(rule: &'static str, path: &'static str, body: &'static str) -> Case {
    Case {
        rule,
        path,
        header: "",
        body,
    }
}

const CASES: &[Case] = &[
    case(
        "migration-needs-lock-timeout",
        MIGRATION_PATH,
        r#"fn f() { let m = "ALTER TABLE users ADD COLUMN age INT"; }"#,
    ),
    case(
        "sql-add-constraint-not-valid",
        SRC_PATH,
        r#"fn f() { let m = "ALTER TABLE t ADD CONSTRAINT t_age_chk CHECK (age > 0);"; }"#,
    ),
    case(
        "sql-advisory-lock-prefer-xact",
        SRC_PATH,
        r#"fn f() { let q = "SELECT pg_advisory_lock(123)"; }"#,
    ),
    case(
        "sql-boolean-column-prefix",
        SRC_PATH,
        r#"fn f() { let m = "CREATE TABLE t (active BOOLEAN NOT NULL)"; }"#,
    ),
    case(
        "sql-constraint-naming-convention",
        SRC_PATH,
        r#"fn f() { let m = "ALTER TABLE t ADD CONSTRAINT user_email UNIQUE (email)"; }"#,
    ),
    case(
        "sql-create-index-concurrently",
        MIGRATION_PATH,
        r#"fn f() { let q = "CREATE INDEX idx_email ON users(email)"; }"#,
    ),
    case(
        "sql-fk-naming-convention",
        SRC_PATH,
        r#"fn f() { let m = "ALTER TABLE t ADD CONSTRAINT user_fk FOREIGN KEY (user_id) REFERENCES users(id)"; }"#,
    ),
    case(
        "sql-no-between-timestamp",
        SRC_PATH,
        r#"fn f() { let q = "SELECT * FROM events WHERE created_at BETWEEN '2024-01-01' AND '2024-12-31'"; }"#,
    ),
    case(
        "sql-no-disable-autovacuum",
        SRC_PATH,
        r#"fn f() { let m = "ALTER TABLE t SET (autovacuum_enabled = false)"; }"#,
    ),
    case(
        "sql-no-float-for-money",
        SRC_PATH,
        r#"fn f() { let s = "CREATE TABLE x (price FLOAT NOT NULL)"; }"#,
    ),
    case(
        "sql-no-function-on-indexed-column",
        SRC_PATH,
        r#"fn f() { let q = "SELECT id FROM user WHERE LOWER(email) = 'a'"; }"#,
    ),
    case(
        "sql-no-is-deleted-boolean",
        SRC_PATH,
        r#"fn f() { let m = "CREATE TABLE t (is_deleted BOOLEAN NOT NULL)"; }"#,
    ),
    case(
        "sql-no-like-wildcard-prefix",
        SRC_PATH,
        r##"fn f() { let q = r#"SELECT * FROM t WHERE name LIKE '%x%'"#; }"##,
    ),
    case(
        "sql-no-now-in-transaction",
        SRC_PATH,
        "fn f() { let q = r#\"BEGIN;\nINSERT INTO log (ts) VALUES (NOW());\nCOMMIT;\"#; }",
    ),
    case(
        "sql-no-offset-pagination",
        SRC_PATH,
        r#"fn f() { let q = "SELECT * FROM users LIMIT 10 OFFSET 100"; }"#,
    ),
    case(
        "sql-no-pg-enum",
        SRC_PATH,
        r#"fn f() { let q = "CREATE TYPE status AS ENUM ('a', 'b')"; }"#,
    ),
    case(
        "sql-no-rename-column",
        SRC_PATH,
        r#"fn f() { let m = "ALTER TABLE account RENAME COLUMN email TO email_address;"; }"#,
    ),
    case(
        "sql-no-reserved-keyword-identifiers",
        SRC_PATH,
        r#"fn f() { let m = "CREATE TABLE user (id INT);"; }"#,
    ),
    case(
        "sql-no-union-when-union-all",
        SRC_PATH,
        r#"fn f() { let q = "SELECT id, name FROM users UNION SELECT id, name FROM users"; }"#,
    ),
    case(
        "sql-no-uuidv4-primary-key",
        SRC_PATH,
        r#"fn f() { let q = "CREATE TABLE t (id UUID PRIMARY KEY DEFAULT gen_random_uuid())"; }"#,
    ),
    case(
        "sql-no-varchar",
        SRC_PATH,
        r#"fn f() { let m = "CREATE TABLE users (name VARCHAR(255))"; }"#,
    ),
    case(
        "sql-prefer-exists-over-in",
        SRC_PATH,
        r#"fn f() { let q = "WHERE id IN (SELECT user_id FROM orders)"; }"#,
    ),
    case(
        "sql-require-search-path",
        MIGRATION_PATH,
        r#"fn f() { let m = "CREATE TABLE account (id INT);"; }"#,
    ),
    case(
        "sql-singular-table-names",
        SRC_PATH,
        r#"fn f() { let m = "CREATE TABLE users (id INT);"; }"#,
    ),
    case(
        "sql-validate-constraint-separate-migration",
        MIGRATION_PATH,
        "fn up() {\n    let m = r#\"ALTER TABLE t ADD CONSTRAINT t_a_chk CHECK (a > 0) NOT VALID;\n    ALTER TABLE t VALIDATE CONSTRAINT t_a_chk;\"#;\n}",
    ),
    case(
        "no-ecb-mode",
        SRC_PATH,
        r#"fn f() { let mode = "aes-128-ecb"; }"#,
    ),
    case(
        "no-verb-in-rest-url",
        SRC_PATH,
        r#"fn f() { let u = "/api/createOrder"; }"#,
    ),
    Case {
        rule: "no-insecure-jwt",
        path: SRC_PATH,
        header: "use jsonwebtoken::Algorithm;\n",
        body: r#"fn f() { let alg = Algorithm::from("none"); }"#,
    },
    case(
        "no-weak-ssl",
        SRC_PATH,
        r#"fn f() { let proto = "SSLv3"; }"#,
    ),
];

#[test]
fn shipped_example_is_flagged() {
    let missed: Vec<&str> = CASES
        .iter()
        .filter(|row| {
            let shipped = format!("{}{}\n", row.header, row.body);
            run_rule_by_id(row.rule, &shipped, row.path).is_empty()
        })
        .map(|row| row.rule)
        .collect();
    assert_eq!(missed, Vec::<&str>::new(), "shipped examples not flagged");
}

#[test]
fn example_in_test_module_is_not_flagged() {
    let flagged: Vec<&str> = CASES
        .iter()
        .filter(|row| {
            let fixture = format!(
                "{}#[cfg(test)]\nmod tests {{\n{}\n}}\n",
                row.header, row.body
            );
            !run_rule_by_id(row.rule, &fixture, row.path).is_empty()
        })
        .map(|row| row.rule)
        .collect();
    assert_eq!(flagged, Vec::<&str>::new(), "test-only fixtures flagged");
}
