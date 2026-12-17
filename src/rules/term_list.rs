//! Fixed term lists matched in one pass over a comment.
//!
//! One compiled automaton per list scans a comment once.
//! A loop per term would scan it once per term.

use aho_corasick::AhoCorasick;

/// A compiled list of ASCII terms, matched ASCII-case-insensitively.
///
/// The fold touches exactly the bytes `to_ascii_lowercase` touches.
/// A Unicode fold (`(?i)` in `regex`) would also read `\u{212A}` as `k`.
pub struct TermList {
    matcher: AhoCorasick,
}

/// One occurrence of a term.
/// Ordered by list index, then byte position: the order a rule reports in.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct TermMatch {
    pub index: usize,
    pub start: usize,
    pub end: usize,
}

impl TermList {
    /// Compile `terms`.
    ///
    /// # Panics
    ///
    /// When the automaton exceeds aho-corasick's size limits, which a list of
    /// short literal terms cannot reach.
    pub fn new(terms: &[&str]) -> Self {
        let matcher = AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .build(terms)
            .expect("a list of short literal terms fits the automaton limits");
        Self { matcher }
    }

    /// Every occurrence of every term in `text`, in no particular order.
    ///
    /// A neighbour that is not an ASCII letter is a word boundary.
    /// Overlapping occurrences are all reported.
    pub fn bounded_matches<'t>(
        &'t self,
        text: &'t str,
    ) -> impl Iterator<Item = TermMatch> + 't {
        let bytes = text.as_bytes();
        self.matcher
            .find_overlapping_iter(text)
            .filter(move |m| {
                (m.start() == 0 || !bytes[m.start() - 1].is_ascii_alphabetic())
                    && bytes.get(m.end()).is_none_or(|b| !b.is_ascii_alphabetic())
            })
            .map(|m| TermMatch {
                index: m.pattern().as_usize(),
                start: m.start(),
                end: m.end(),
            })
    }

    /// True when any term occurs anywhere in `text`, word boundaries ignored.
    pub fn occurs_in(&self, text: &str) -> bool {
        self.matcher.is_match(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(terms: &TermList, text: &str) -> Vec<TermMatch> {
        let mut found: Vec<_> = terms.bounded_matches(text).collect();
        found.sort_unstable();
        found
    }

    #[test]
    fn reports_overlapping_terms_at_word_boundaries_only() {
        let terms = TermList::new(&["deep dive", "dive"]);
        let found = sorted(&terms, "A Deep Dive, diver, dive");
        let spans: Vec<_> = found.iter().map(|m| (m.index, m.start, m.end)).collect();
        assert_eq!(spans, vec![(0, 2, 11), (1, 7, 11), (1, 20, 24)]);
    }

    #[test]
    fn digits_underscores_and_non_ascii_bytes_are_boundaries() {
        let terms = TermList::new(&["just"]);
        let starts: Vec<_> = sorted(&terms, "1just _just éjust xjust")
            .iter()
            .map(|m| m.start)
            .collect();
        assert_eq!(starts, vec![1, 7, 14]);
    }

    #[test]
    fn folds_ascii_case_but_not_unicode_lookalikes() {
        let terms = TermList::new(&["kind"]);
        assert!(terms.occurs_in("KIND"));
        assert!(!terms.occurs_in("\u{212A}ind"));
    }
}
