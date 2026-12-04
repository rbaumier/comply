mod text;

use crate::diagnostic::Severity;
use crate::files::Language;
use crate::rules::RuleDef;
use crate::rules::backend::Backend;
use crate::rules::meta::RuleMeta;

pub const META: RuleMeta = RuleMeta {
    id: "file-size-limit",
    description: "Source file exceeds the recommended line count.",
    remediation: "Split the file into smaller, focused modules.",
    severity: Severity::Error,
    doc_url: None,
    categories: &["code-quality"],

    skip_in_test_dir: false,
    skip_in_relaxed_dir: false,
};

/// The characters ending a row in some language.
/// git and `str::lines` end rows at LF only.
pub(crate) const ROW_ENDS: [char; 4] = ['\n', '\r', '\u{2028}', '\u{2029}'];

/// How many lines `text` holds, as its language ends them.
/// CRLF ends one line. So does a lone CR, LS or PS.
pub(crate) fn line_count(text: &str) -> usize {
    let crlf_ends = text.matches("\r\n").count();
    text.split_terminator(ROW_ENDS)
        .count()
        .saturating_sub(crlf_ends)
}

pub fn register() -> RuleDef {
    RuleDef {
        meta: META,
        backends: vec![
            (Language::TypeScript, Backend::Text(Box::new(text::Check))),
            (Language::JavaScript, Backend::Text(Box::new(text::Check))),
            (Language::Tsx, Backend::Text(Box::new(text::Check))),
            (Language::Rust, Backend::Text(Box::new(text::Check))),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each row end counts once, CRLF included.
    #[test]
    fn every_row_end_counts_one_line() {
        let text = "a\n\nb\n";
        let expected = text.lines().count();
        for end in ["\n", "\r\n", "\r", "\u{2028}", "\u{2029}"] {
            assert_eq!(line_count(&text.replace('\n', end)), expected, "{end:?}");
        }
        for (text, expected) in [("", 0), ("a", 1), ("a\r\nb", 2), ("\r\n\r\n", 2)] {
            assert_eq!(line_count(text), expected, "{text:?}");
        }
    }
}
