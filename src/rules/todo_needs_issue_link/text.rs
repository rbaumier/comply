//! todo-needs-issue-link text backend — scan comments for TODO/FIXME/HACK
//! markers that lack an issue reference (#1234, JIRA-456, or URL).

use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::backend::{CheckCtx, TextCheck};
use std::cell::OnceCell;
use std::path::Path;

#[derive(Debug)]
pub struct Check;

const MARKERS: [&str; 3] = ["TODO", "FIXME", "HACK"];

/// The comment bytes of a file, parsed on first use.
struct CommentMask<'a> {
    path: &'a Path,
    source: &'a str,
    bytes: OnceCell<Option<Vec<bool>>>,
}

impl CommentMask<'_> {
    /// Whether the file's language comments out byte `at`.
    /// A language without a mask trusts the line.
    fn covers(&self, at: usize) -> bool {
        self.bytes
            .get_or_init(|| crate::ignore_comments::language_comments::bytes(self.path, self.source))
            .as_ref()
            .is_none_or(|mask| mask.get(at).copied().unwrap_or(false))
    }
}

/// A source line and the byte offset it starts at.
#[derive(Clone, Copy)]
struct Line<'a> {
    start: usize,
    text: &'a str,
}

/// Find a TODO/FIXME/HACK marker inside a comment on `line`.
/// Returns the marker and the comment text after it.
///
/// Markers in strings or code spans are skipped.
fn find_marker_in_comment<'a>(
    line: Line<'a>,
    mask: &CommentMask,
) -> Option<(&'static str, &'a str)> {
    let text = line.text;
    let comment_start = text.find("//").or_else(|| text.find("/*")).or_else(|| {
        // Handle continuation lines inside block comments (lines starting
        // with optional whitespace then `*`).  We only match `*` that is NOT
        // followed by `/` (that would be the closing `*/`).
        let trimmed = text.trim_start();
        if trimmed.starts_with('*') && !trimmed.starts_with("*/") {
            Some(text.len().saturating_sub(trimmed.len()))
        } else {
            None
        }
    })?;
    let after = &text[comment_start..];
    MARKERS.iter().find_map(|marker| {
        after.match_indices(marker).find_map(|(pos, _)| {
            let is_in_code_span = !after[..pos].matches('`').count().is_multiple_of(2);
            let at = line.start.saturating_add(comment_start).saturating_add(pos);
            let is_marker = !is_in_code_span && mask.covers(at);
            let rest = || within_comment(&after[pos..][marker.len()..], at.saturating_add(marker.len()), mask);
            is_marker.then(|| (*marker, rest()))
        })
    })
}

/// `rest` cut where its comment ends.
/// It starts at byte `at` of the file.
fn within_comment<'a>(rest: &'a str, at: usize, mask: &CommentMask) -> &'a str {
    let end = rest
        .char_indices()
        .find(|(offset, _)| !mask.covers(at.saturating_add(*offset)))
        .map_or(rest.len(), |(offset, _)| offset);
    &rest[..end]
}

/// Check whether `rest` (text after the marker) contains an issue reference.
fn has_issue_ref(rest: &str, allow_url: bool) -> bool {
    if allow_url && ["http://", "https://"].iter().any(|s| rest.contains(s)) {
        return true;
    }
    // A key inside a refused URL is not a reference.
    rest.split(|c: char| c.is_whitespace() || c == '(' || c == ')')
        .filter(|word| !word.starts_with("http"))
        .any(|word| {
            let bytes = word.as_bytes();
            bytes
                .windows(2)
                .any(|w| matches!(w, [b'#', d] if d.is_ascii_digit()))
                || bytes.windows(3).any(
                    |w| matches!(w, [k, b'-', d] if k.is_ascii_uppercase() && d.is_ascii_digit()),
                )
        })
}

/// Whether `line` continues the marker's comment block.
///
/// It opens with `//`, `/*`, or `*` but not `*/`.
/// Indentation is ignored.
/// The opener must be a comment of the file's language.
fn is_comment_continuation(line: Line, mask: &CommentMask) -> bool {
    let trimmed = line.text.trim_start();
    let has_opener = trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || (trimmed.starts_with('*') && !trimmed.starts_with("*/"));
    let indent = line.text.len().saturating_sub(trimmed.len());
    has_opener && mask.covers(line.start.saturating_add(indent))
}

/// Scan the comment lines immediately following the marker's line for an issue
/// reference. The marker is satisfied when its own contiguous comment block
/// documents the reference on a following line:
///
/// ```text
/// // FIXME: temporary fix for a libc bug
/// // https://github.com/rust-lang/libc/pull/704
/// ```
///
/// The scan starts at `lines[start]` (the line after the marker) and walks
/// forward while each line is a comment continuation. It stops — without
/// inspecting that line — at the first line that is not a comment, is
/// blank/whitespace-only (a gap breaks the block), or carries its own marker
/// (that block belongs to the next TODO, not this one).
fn block_has_ref(lines: &[Line], start: usize, allow_url: bool, mask: &CommentMask) -> bool {
    for &line in &lines[start..] {
        if !is_comment_continuation(line, mask) {
            return false;
        }
        if find_marker_in_comment(line, mask).is_some() {
            return false;
        }
        if has_issue_ref(line.text, allow_url) {
            return true;
        }
    }
    false
}

/// The lines of `source`, each with its starting byte.
fn lines_of(source: &str) -> Vec<Line<'_>> {
    let mut start = 0_usize;
    source
        .split_inclusive('\n')
        .map(|raw| {
            let text = raw.strip_suffix('\n').unwrap_or(raw);
            let line = Line {
                start,
                text: text.strip_suffix('\r').unwrap_or(text),
            };
            start = start.saturating_add(raw.len());
            line
        })
        .collect()
}

/// The marker on line `idx`, unless an issue backs it.
fn unlinked_marker(
    lines: &[Line],
    idx: usize,
    allow_url: bool,
    mask: &CommentMask,
) -> Option<&'static str> {
    let (marker, rest) = find_marker_in_comment(*lines.get(idx)?, mask)?;
    let is_linked = has_issue_ref(rest, allow_url)
        || block_has_ref(lines, idx.saturating_add(1), allow_url, mask);
    (!is_linked).then_some(marker)
}

impl TextCheck for Check {
    fn check(&self, ctx: &CheckCtx) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();
        let lines = lines_of(ctx.source);
        let allow_url = ctx.config.bool_flag(super::META.id, "allow_url", ctx.lang);
        let mask = CommentMask {
            path: ctx.path,
            source: ctx.source,
            bytes: OnceCell::new(),
        };

        for idx in 0..lines.len() {
            let Some(marker) = unlinked_marker(&lines, idx, allow_url, &mask) else {
                continue;
            };

            let message = if allow_url {
                format!(
                    "{marker} comment is missing an issue reference — \
                     add a ticket number or URL (e.g. `{marker}(#1234)` or `{marker}(https://...)`)."
                )
            } else {
                format!("{marker} comment is missing an issue number: write `{marker}(#1234)`.")
            };

            diagnostics.push(Diagnostic {
                path: std::sync::Arc::clone(&ctx.path_arc),
                line: idx + 1,
                column: 1,
                rule_id: "todo-needs-issue-link".into(),
                message,
                severity: Severity::Error,
                span: None,
            });
        }
        diagnostics
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn run(source: &str) -> Vec<Diagnostic> {
        Check.check(&CheckCtx::for_test(Path::new("t.ts"), source))
    }

    // --- Should pass (no diagnostic) ---

    #[test]
    fn todo_with_github_issue() {
        assert!(run("// TODO(#1234): migrate to v2").is_empty());
    }

    #[test]
    fn todo_with_github_issue_no_parens() {
        assert!(run("// TODO #1234 migrate to v2").is_empty());
    }

    #[test]
    fn todo_with_jira_key() {
        assert!(run("// TODO(JIRA-456): migrate to v2").is_empty());
    }

    #[test]
    fn todo_with_jira_key_no_parens() {
        assert!(run("// TODO PROJ-789 migrate to v2").is_empty());
    }

    #[test]
    fn todo_with_url() {
        assert!(run("// TODO(https://github.com/org/repo/issues/42): fix this").is_empty());
    }

    #[test]
    fn todo_with_http_url() {
        assert!(run("// TODO http://tracker.example.com/123 fix this").is_empty());
    }

    #[test]
    fn fixme_with_issue() {
        assert!(run("// FIXME(#99): broken on edge case").is_empty());
    }

    #[test]
    fn hack_with_issue() {
        assert!(run("// HACK(#5): workaround for upstream bug").is_empty());
    }

    #[test]
    fn code_variable_not_flagged() {
        assert!(run("let todo = 5;").is_empty());
    }

    #[test]
    fn code_string_not_flagged() {
        assert!(run(r#"const msg = "TODO: implement";"#).is_empty());
    }

    // --- Should flag (diagnostic emitted) ---

    #[test]
    fn todo_without_ref() {
        let diags = run("// TODO: fix this later");
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("TODO"));
    }

    #[test]
    fn fixme_without_ref() {
        let diags = run("// FIXME: broken on edge case");
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("FIXME"));
    }

    #[test]
    fn hack_without_ref() {
        let diags = run("// HACK: workaround");
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("HACK"));
    }

    #[test]
    fn todo_in_block_comment() {
        let diags = run("/* TODO: fix this */");
        assert_eq!(diags.len(), 1);
    }

    #[test]
    fn todo_in_block_comment_with_ref() {
        assert!(run("/* TODO(#42): fix this */").is_empty());
    }

    #[test]
    fn multiple_todos() {
        let src = "// TODO: first\n// TODO(#1): second\n// FIXME: third\n";
        let diags = run(src);
        assert_eq!(diags.len(), 2); // first and third flagged
    }

    #[test]
    fn line_numbers_correct() {
        let src = "let x = 1;\n// TODO: fix\nlet y = 2;\n";
        let diags = run(src);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].line, 2);
    }

    #[test]
    fn ref_on_following_comment_line() {
        // The issue shape: marker on one line, URL on the next comment line.
        let src = "// FIXME: temporary fix for a libc bug\n\
                   // https://github.com/rust-lang/libc/pull/704\n";
        assert!(run(src).is_empty());
    }

    #[test]
    fn ref_on_following_comment_line_issue_number() {
        let src = "// TODO: migrate to v2\n// see #1234 for context\n";
        assert!(run(src).is_empty());
    }

    #[test]
    fn ref_two_comment_lines_below() {
        // The reference may sit further down the contiguous block.
        let src = "// FIXME: this is a long explanation\n\
                   // that wraps across several comment lines\n\
                   // https://github.com/org/repo/issues/9\n";
        assert!(run(src).is_empty());
    }

    #[test]
    fn no_ref_in_block_still_flagged() {
        // A multi-line comment block with no reference anywhere is flagged.
        let src = "// FIXME: this is broken\n// and we should fix it someday\n";
        let diags = run(src);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].line, 1);
    }

    #[test]
    fn blank_gap_breaks_the_block() {
        // A blank line separates the marker from the later comment with the
        // URL — they are not the same block, so the marker is still flagged.
        let src = "// TODO: fix this\n\n// https://github.com/org/repo/issues/1\n";
        let diags = run(src);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].line, 1);
    }

    #[test]
    fn non_comment_line_breaks_the_block() {
        // Code follows the marker before any reference — still flagged.
        let src = "// TODO: fix this\nlet x = 1; // https://example.com/1\n";
        let diags = run(src);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].line, 1);
    }

    #[test]
    fn next_marker_does_not_satisfy_previous() {
        // The second marker carries the URL, but it is its own TODO; the first
        // marker's block stops at it and the first is still flagged.
        let src = "// TODO: first thing\n// TODO: second thing #42\n";
        let diags = run(src);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].line, 1);
    }

    #[test]
    fn no_panic_on_multibyte_chars() {
        // Emoji before the URL pattern — used to panic on char boundary
        assert!(run("// TODO 💡 https://github.com/org/repo/issues/1").is_empty());
        let diags = run("// TODO 💡💡💡 fix this later");
        assert_eq!(diags.len(), 1);
    }

    fn run_without_url(source: &str) -> Vec<Diagnostic> {
        let project_dir = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(
            project_dir.path().join("comply.toml"),
            "[rules.todo-needs-issue-link]\nallow_url = false\n",
        )
        .expect("write cfg");
        let config = crate::config::Config::load_from(project_dir.path()).expect("load cfg");
        let ctx = CheckCtx {
            config: &config,
            ..CheckCtx::for_test(Path::new("t.ts"), source)
        };
        Check.check(&ctx)
    }

    #[test]
    fn url_disallowed_flags_url_and_names_hash_form() {
        let diags = run_without_url(
            "// TODO(https://x/1)\n// TODO: x\n// https://x/1\n// TODO(https://jira.x/browse/ABC-12)\n",
        );
        assert_eq!(diags.len(), 3);
        assert!(diags[0].message.contains("TODO(#1234)"));
        assert!(!diags[0].message.contains("https"));
    }

    #[test]
    fn url_disallowed_accepts_issue_number() {
        assert!(run_without_url("// TODO(#12)").is_empty());
    }

    /// Runs the backend registered for the language of `path`.
    fn run_at(path: &str, source: &str) -> Vec<Diagnostic> {
        crate::rules::test_helpers::run_rule_by_id(super::super::META.id, source, path)
    }

    /// Per language: a string marker, then a comment marker.
    const LANGUAGES: [(&str, &str, &str); 5] = [
        (
            "t.rs",
            "fn f() { let s = \"// TODO: x\"; }\n",
            "fn f() {} // TODO: fix\n",
        ),
        (
            "t.ts",
            "const s: string = \"// TODO: x\";\n",
            "const s = 1; // TODO: fix\n",
        ),
        ("t.js", "const s = '// TODO: x';\n", "// TODO: fix\nconst s = 1;\n"),
        (
            "t.tsx",
            "const s = `\n// TODO: x\n`;\n",
            "const a = <div />; // TODO: fix\n",
        ),
        (
            "t.vue",
            "<script>\nconst s = \"// TODO: x\";\n</script>\n",
            "<script>\n// TODO: fix\n</script>\n",
        ),
    ];

    #[test]
    fn marker_in_string_not_flagged_in_any_language() {
        let flagged: Vec<&str> = LANGUAGES
            .iter()
            .filter(|(path, in_string, _)| !run_at(path, in_string).is_empty())
            .map(|(path, _, _)| *path)
            .collect();
        assert_eq!(flagged, Vec::<&str>::new());
    }

    #[test]
    fn real_comment_still_flagged_in_every_language() {
        let missed: Vec<&str> = LANGUAGES
            .iter()
            .filter(|(path, _, in_comment)| run_at(path, in_comment).len() != 1)
            .map(|(path, _, _)| *path)
            .collect();
        assert_eq!(missed, Vec::<&str>::new());
    }

    #[test]
    fn marker_in_multiline_raw_string_not_flagged() {
        let src = "fn t() {\n    let s = r#\"\n * TODO: clone it\n // FIXME: x\n\"#;\n}\n";
        assert!(run_at("t.rs", src).is_empty());
    }

    #[test]
    fn marker_in_doc_code_span_not_flagged() {
        let src = "/// Skips a trailing `TODO:` marker.\n//! Like `// FIXME [2024-12-31]: x`.\nfn f() {}\n";
        assert!(run_at("t.rs", src).is_empty());
    }

    #[test]
    fn marker_after_closed_code_span_flagged() {
        let src = "/// See `run`. TODO: document errors.\nfn f() {}\n";
        assert_eq!(run_at("t.rs", src).len(), 1);
    }

    #[test]
    fn comment_after_url_string_flagged() {
        let src = "fn f() { let u = \"https://x\"; } // TODO: fix\n";
        let diags = run_at("t.rs", src);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].line, 1);
    }

    #[test]
    fn string_line_does_not_continue_block() {
        // A reference inside a string is no comment.
        let src = "const s = 1; /* TODO: fix */ const t = `\n// see #12\n`;\n";
        assert_eq!(run_at("t.ts", src).len(), 1);
    }

    // Code after the comment holds no reference.
    #[test]
    fn a_reference_past_the_comment_end_does_not_link() {
        let src = "/* TODO: dark mode */ const c = \"#333\";\n";
        assert_eq!(run_at("t.ts", src).len(), 1);
    }
}
