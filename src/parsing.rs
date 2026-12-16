//! Shared tree-sitter grammar setup.

use crate::files::Language;
use tree_sitter::Parser;

/// Map a `crate::files::Language` to the corresponding tree-sitter grammar
/// `Language` object, or `None` for languages we don't have a grammar for
/// (e.g. Toml/Json/Sql).
pub(crate) fn ts_language_for(language: Language) -> Option<tree_sitter::Language> {
    Some(match language {
        Language::TypeScript | Language::JavaScript => {
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
        }
        Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        Language::Rust => tree_sitter_rust::LANGUAGE.into(),
        Language::Vue => tree_sitter_vue_updated::language(),
        Language::Css => tree_sitter_css::LANGUAGE.into(),
        Language::Yaml => tree_sitter_yaml::LANGUAGE.into(),
        Language::Dockerfile => tree_sitter_dockerfile_updated::language(),
        Language::Toml
        | Language::Json
        | Language::Sql
        | Language::Markdown
        | Language::Html
        | Language::Nginx => return None,
    })
}

/// Configure the parser for the language and parse the source.
///
/// Returns None when no tree-sitter grammar is bundled for the language.
pub(crate) fn parse_with_grammar(
    parser: &mut Parser,
    language: Language,
    source: &[u8],
) -> Option<tree_sitter::Tree> {
    let lang = ts_language_for(language)?;
    parser.set_language(&lang).ok()?;
    parser.parse(source, None)
}

/// One file's tree-sitter tree, parsed on first demand and shared by every
/// extractor that reads the file in the same pass.
///
/// A file whose extractors all reject it before asking for the tree is never
/// parsed. A failed parse is memoized too.
pub(crate) struct SharedParse<'a> {
    language: Language,
    source: &'a str,
    parser: &'a mut Parser,
    tree: Option<Option<tree_sitter::Tree>>,
}

impl<'a> SharedParse<'a> {
    pub(crate) fn new(parser: &'a mut Parser, language: Language, source: &'a str) -> Self {
        Self {
            language,
            source,
            parser,
            tree: None,
        }
    }

    pub(crate) fn source(&self) -> &'a str {
        self.source
    }

    pub(crate) fn tree(&mut self) -> Option<&tree_sitter::Tree> {
        self.tree
            .get_or_insert_with(|| {
                parse_with_grammar(self.parser, self.language, self.source.as_bytes())
            })
            .as_ref()
    }

    /// The parser behind the shared tree, for nested parses (a Vue SFC's
    /// `<script>` blocks). It may be left on another grammar.
    pub(crate) fn parser(&mut self) -> &mut Parser {
        self.parser
    }

    #[cfg(test)]
    pub(crate) fn has_parsed(&self) -> bool {
        self.tree.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_parse_parses_once_for_every_consumer() {
        let mut parser = Parser::new();
        let mut shared = SharedParse::new(&mut parser, Language::Rust, "fn main() {}");
        assert!(!shared.has_parsed());
        let first = shared.tree().map(|tree| tree.root_node().id());
        // A nested parse on the same parser must not replace the shared tree.
        parse_with_grammar(shared.parser(), Language::TypeScript, b"let x = 1;");
        let second = shared.tree().map(|tree| tree.root_node().id());
        let third = shared.tree().map(|tree| tree.root_node().id());
        assert!(first.is_some());
        assert_eq!(first, second);
        assert_eq!(second, third);
    }

    #[test]
    fn shared_parse_memoizes_a_language_without_grammar() {
        let mut parser = Parser::new();
        let mut shared = SharedParse::new(&mut parser, Language::Toml, "a = 1");
        assert!(shared.tree().is_none());
        assert!(shared.has_parsed());
    }
}
