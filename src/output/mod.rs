//! Output formatter — renders diagnostics in two wire formats:
//!
//! - **ESLint-like** (`format_eslint`) for humans and grep-based tools.
//!   Each line: `path:line:col: severity [rule-id] message`
//! - **JSON** (`format_json`) for editors, CI dashboards, and anything
//!   that wants structured data. One object per diagnostic, sorted by
//!   path then line.
//!
//! A third, miette-powered pretty renderer lives in the `pretty` submodule
//! and is re-exported as `render_pretty`. The shared line/col→byte-span
//! resolver it depends on lives in `span_resolver` and is used only by
//! `pretty` — intentionally module-private.

mod pretty;
mod span_resolver;

pub use pretty::render_pretty;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::diagnostic::{Diagnostic, Severity};
use regex::Regex;
use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::LazyLock;

/// Controls, format characters such as bidi overrides, and line breaks.
/// A terminal acts on them instead of showing them.
static HIDDEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]").expect("a valid class"));

/// The same characters, bar newlines and tabs.
static HIDDEN_IN_LINES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]--[\t\n]]").expect("a valid class"));

/// `text` on one line, every hidden character escaped.
/// Text from the judged repo or a tool passes here.
pub(crate) fn one_line(text: &str) -> Cow<'_, str> {
    escaped(&HIDDEN, text)
}

/// `text` as a block of lines: newlines and tabs stay.
pub(crate) fn lines(text: &str) -> Cow<'_, str> {
    escaped(&HIDDEN_IN_LINES, text)
}

/// Prints `message` on stderr, as a comply warning.
pub(crate) fn warn(message: &str) {
    eprintln!("comply: {}", lines(message));
}

/// A path on one output line.
pub(crate) fn path_line(path: &std::path::Path) -> String {
    one_line(&path.display().to_string()).into_owned()
}

/// Whether `lines` would escape a character of `text`.
pub(crate) fn has_hidden(text: &str) -> bool {
    HIDDEN_IN_LINES.is_match(text)
}

/// `text` with each character `hidden` matches escaped.
/// Escaping twice changes nothing.
fn escaped<'a>(hidden: &Regex, text: &'a str) -> Cow<'a, str> {
    hidden.replace_all(text, |found: &regex::Captures<'_>| {
        found[0]
            .chars()
            .flat_map(char::escape_default)
            .collect::<String>()
    })
}

/// Average bytes per ESLint-line — used to pre-size the output buffer to
/// avoid log-N reallocations on long diagnostic lists. Picked from observation:
/// `path:line:col: error [rule-id] message` averages ~120 bytes in practice.
const BYTES_PER_LINE_HINT: usize = 120;

/// Appends one diagnostic as an eslint-like single line. Shared between
/// `format_eslint` (the public piped/CI formatter) and the pretty renderer's
/// unreadable-file fallback path so both wire formats stay byte-identical.
pub(super) fn write_eslint_line(out: &mut String, d: &Diagnostic) {
    let severity = match d.severity {
        Severity::Error => "error",
    };
    // Writing to a String via fmt::Write is infallible.
    writeln!(
        out,
        "{}:{}:{}: {} [{}] {}",
        path_line(&d.path),
        d.line,
        d.column,
        severity,
        d.rule_id,
        one_line(&d.message),
    )
    .expect("fmt::Write into String is infallible");
}

/// Format diagnostics as ESLint-like single-line output.
pub fn format_eslint(diagnostics: &[Diagnostic]) -> String {
    let mut out = String::with_capacity(diagnostics.len() * BYTES_PER_LINE_HINT);
    for diag in diagnostics {
        write_eslint_line(&mut out, diag);
    }
    out
}

/// Format diagnostics as a JSON array — one object per violation.
/// Stable shape so editors and CI tools can depend on it.
pub fn format_json(diagnostics: &[Diagnostic]) -> Result<String> {
    // Serialize borrowing structs directly instead of building an intermediate
    // `serde_json::Value` tree (one heap-allocated map per diagnostic). Field
    // order matches the historical insertion order so the wire bytes are
    // unchanged. `collect_str` streams the path's lossy display form straight
    // into the serializer — no per-diagnostic `String` allocation.
    fn serialize_display_path<S: serde::Serializer>(
        path: &std::path::Path,
        s: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        s.collect_str(&path.display())
    }

    #[derive(Serialize)]
    struct JsonDiag<'a> {
        #[serde(serialize_with = "serialize_display_path")]
        path: &'a std::path::Path,
        line: usize,
        column: usize,
        #[serde(rename = "ruleId")]
        rule_id: &'a str,
        message: &'a str,
        severity: &'static str,
    }

    let payload: Vec<JsonDiag> = diagnostics
        .iter()
        .map(|d| JsonDiag {
            path: d.path.as_ref(),
            line: d.line,
            column: d.column,
            rule_id: d.rule_id.as_ref(),
            message: d.message.as_ref(),
            severity: match d.severity {
                Severity::Error => "error",
            },
        })
        .collect();
    serde_json::to_string_pretty(&payload).context("failed to serialize diagnostics as JSON")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn diag(severity: Severity) -> Diagnostic {
        Diagnostic {
            path: std::sync::Arc::from(Path::new("foo.ts")),
            line: 10,
            column: 5,
            rule_id: "no-throw".into(),
            message: "use Result".into(),
            severity,
            span: None,
        }
    }

    #[test]
    fn empty_diagnostics_produces_empty_string() {
        assert_eq!(format_eslint(&[]), "");
    }

    #[test]
    fn formats_error_severity_correctly() {
        let out = format_eslint(&[diag(Severity::Error)]);
        assert_eq!(out, "foo.ts:10:5: error [no-throw] use Result\n");
    }

    #[test]
    fn multiple_diagnostics_each_on_own_line() {
        let out = format_eslint(&[diag(Severity::Error), diag(Severity::Error)]);
        assert_eq!(out.lines().count(), 2);
    }

    #[test]
    fn json_format_produces_array() {
        let out = format_json(&[diag(Severity::Error)]).unwrap();
        assert!(out.starts_with('['));
        assert!(out.contains("\"ruleId\": \"no-throw\""));
        assert!(out.contains("\"severity\": \"error\""));
        assert!(out.contains("\"line\": 10"));
    }

    #[test]
    fn json_format_empty_array_for_no_diagnostics() {
        assert_eq!(format_json(&[]).unwrap(), "[]");
    }

    // A control character cannot forge a line.
    #[test]
    fn a_printed_path_escapes_its_control_characters() {
        let path = Path::new("src/a\nb\u{1b}[31m.rs");
        assert_eq!(path_line(path), "src/a\\nb\\u{1b}[31m.rs");
        assert_eq!(path_line(Path::new("café.ts")), "café.ts");
    }

    // Bidi overrides and line separators hide text too.
    // Lines keep newlines and tabs, nothing else.
    #[test]
    fn hidden_characters_are_escaped_once() {
        let text = "a\u{202e}b\u{2028}c\td\re\n";
        let escaped = "a\\u{202e}b\\u{2028}c\\td\\re\\n";
        assert_eq!(one_line(text), escaped);
        assert_eq!(lines(text), "a\\u{202e}b\\u{2028}c\td\\re\n");
        assert_eq!(one_line(escaped), escaped);
        assert!(matches!(one_line("plain é"), Cow::Borrowed("plain é")));
    }

    // A finding keeps its line.
    #[test]
    fn a_finding_prints_its_hidden_characters_escaped() {
        let mut flawed = diag(Severity::Error);
        flawed.path = std::sync::Arc::from(Path::new("a\u{202e}b.ts"));
        flawed.message = "x\u{1b}[2J\nfake".into();
        let line = format_eslint(&[flawed]);
        assert_eq!(
            line,
            "a\\u{202e}b.ts:10:5: error [no-throw] x\\u{1b}[2J\\nfake\n"
        );
    }

    // JSON escapes on its own. A consumer finds the file.
    #[test]
    fn json_keeps_paths_and_messages_verbatim() {
        let mut finding = diag(Severity::Error);
        finding.path = std::sync::Arc::from(Path::new("src/a\u{200d}b.ts"));
        finding.message = "first\nsecond".into();
        let json: serde_json::Value =
            serde_json::from_str(&format_json(&[finding]).unwrap()).unwrap();
        assert_eq!(json[0]["path"], "src/a\u{200d}b.ts");
        assert_eq!(json[0]["message"], "first\nsecond");
    }
}
