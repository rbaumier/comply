//! Code rustc compiles from files comply reads as no Rust.
//!
//! `#[path]` and `include!` load any file as Rust.
//! comply judges Rust by name, so it refuses such loads.

use anyhow::Result;
use rustc_hash::FxHashSet;
use std::path::{Path, PathBuf};

use crate::cli::ScanMode;
use crate::files::{Language, SourceFile};

/// The most loads one refusal lists.
const LISTED_LOADS: usize = 20;

/// The most file names one `git grep` searches.
const NAMES_PER_GREP: usize = 1_000;

/// The label of the search for loaders.
const GREP: &str = "git grep";

/// The macro loading a file as code.
const INCLUDE: &str = "include";

/// A token of Rust source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token<'a> {
    /// Any token but a string literal.
    Text(&'a str),
    /// A string literal, quotes included.
    Str(&'a str),
}

/// A load of code, as its file spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Load<'a> {
    /// Whether `include!` loads, rather than `#[path]`.
    is_include: bool,
    /// The value naming the loaded file.
    piece: &'a str,
}

impl Load<'_> {
    /// The loaded path, unless escapes or a macro hide it.
    fn path(&self) -> Option<&str> {
        literal(self.piece)
    }

    /// Whether comply reads the loaded file as no Rust.
    /// A hidden path counts too.
    fn is_hidden(&self) -> bool {
        self.path()
            .is_none_or(|path| crate::files::language_of(Path::new(path)) != Some(Language::Rust))
    }

    /// Whether the loaded file bears one of `names`.
    /// A hidden path may bear any.
    fn is_named(&self, names: &FxHashSet<String>) -> bool {
        self.path().is_none_or(|path| {
            let name = Path::new(path).file_name().and_then(|name| name.to_str());
            name.is_some_and(|name| names.contains(name))
        })
    }

    /// The load, as Rust spells it.
    fn spelled(&self) -> String {
        if self.is_include {
            format!("include!({})", self.piece)
        } else {
            format!("#[path = {}]", self.piece)
        }
    }
}

/// Refuses Rust files that load code from other files.
/// A partial run also reads loaders of changed files.
pub(crate) fn refuse(mode: &ScanMode, discovered: &[SourceFile]) -> Result<()> {
    let judged = discovered
        .iter()
        .filter(|file| file.language == Language::Rust);
    let mut listed: Vec<String> = judged
        .flat_map(|file| listed_loads(&file.path, &file.path, |_| true))
        .collect();
    if !matches!(mode, ScanMode::All(_)) {
        listed.extend(loads_of_changed(mode)?);
    }
    listed.sort_unstable();
    listed.dedup();
    if listed.is_empty() {
        return Ok(());
    }
    let more = listed.len().saturating_sub(LISTED_LOADS);
    listed.truncate(LISTED_LOADS);
    let tail = if more == 0 {
        String::new()
    } else {
        format!("; and {more} more")
    };
    let what = format!(
        "rustc compiles code from these files, but comply judges Rust in .rs files only, \
         so that code would go unjudged. {}{tail}: name each loaded file .rs",
        listed.join("; ")
    );
    Err(crate::toolchain::ToolchainError::Unusable { what }.into())
}

/// Hidden loads of the changed files not named `.rs`.
/// Their loaders may lie outside the run.
fn loads_of_changed(mode: &ScanMode) -> Result<Vec<String>> {
    let names: FxHashSet<String> = crate::files::changed_names(mode)?
        .iter()
        .filter(|path| crate::files::language_of(path) != Some(Language::Rust))
        .filter_map(|path| path.file_name()?.to_str().map(str::to_owned))
        .collect();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let top = crate::files::git_toplevel(Path::new("."))?;
    let cwd = std::env::current_dir()?;
    let mut sorted: Vec<&str> = names.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    let mut loaders = Vec::new();
    for chunk in sorted.chunks(NAMES_PER_GREP) {
        loaders.extend(loaders_naming(mode, &top, chunk)?);
    }
    crate::index_view::load(&loaders)?;
    let listed = loaders.iter().flat_map(|path| {
        let shown = crate::files::named_from(&cwd, path);
        listed_loads(path, &shown, |load| load.is_named(&names))
    });
    Ok(listed.collect())
}

/// Rust files of the judged revision spelling one of `names`.
fn loaders_naming(mode: &ScanMode, top: &Path, names: &[&str]) -> Result<Vec<PathBuf>> {
    let (flag, revision) = match mode {
        ScanMode::Staged => (Some("--cached"), None),
        ScanMode::WorkingTree => (Some("--untracked"), None),
        ScanMode::LastCommit => (None, Some("HEAD")),
        ScanMode::Commit(sha) => (None, Some(sha.as_str())),
        ScanMode::Range(_, to) => (None, Some(to.as_str())),
        ScanMode::All(_) => (None, None),
    };
    let mut cmd = crate::index_view::git_in(top);
    cmd.args(["grep", "-l", "-z", "--full-name", "-F"])
        .args(flag);
    for name in names {
        cmd.arg("-e").arg(name);
    }
    cmd.args(revision).args(["--", ":(top,icase)*.rs"]);
    let output = crate::files::run_git(&mut cmd, GREP)?;
    // git grep exits 1 when no file matches.
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err(crate::files::git_failure(GREP, &output).into());
    }
    // A revision search prefixes each name with the revision.
    let prefix = revision.map(|rev| format!("{rev}:")).unwrap_or_default();
    let paths = output
        .stdout
        .split(|&byte| byte == 0)
        .filter(|record| !record.is_empty())
        .map(|record| record.strip_prefix(prefix.as_bytes()).unwrap_or(record))
        .filter_map(crate::index_view::path_of);
    Ok(paths.map(|path| top.join(path)).collect())
}

/// The hidden loads `keep` picks in the Rust file `path`.
/// Each is listed under the name `shown`.
fn listed_loads(path: &Path, shown: &Path, keep: impl Fn(&Load<'_>) -> bool) -> Vec<String> {
    // An unreadable file is noted where it is read.
    let Ok(text) = crate::index_view::read_to_string(path) else {
        return Vec::new();
    };
    if !text.contains(INCLUDE) && !text.contains("path") {
        return Vec::new();
    }
    let tokens = tokens(&text);
    loads(&tokens)
        .iter()
        .filter(|load| load.is_hidden() && keep(load))
        .map(|load| format!("{}: {}", shown.display(), load.spelled()))
        .collect()
}

/// The tokens of Rust source `text`, comments left out.
fn tokens(text: &str) -> Vec<Token<'_>> {
    let mut parser = tree_sitter::Parser::new();
    let source = text.as_bytes();
    let Some(tree) = crate::parsing::parse_with_grammar(&mut parser, Language::Rust, source) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        let piece = text.get(node.byte_range()).unwrap_or_default();
        match node.kind() {
            // A comment loads nothing.
            "line_comment" | "block_comment" => {}
            "string_literal" | "raw_string_literal" => found.push(Token::Str(piece)),
            _ if node.child_count() == 0 => found.push(Token::Text(piece)),
            _ => {
                let mut cursor = node.walk();
                let children: Vec<_> = node.children(&mut cursor).collect();
                pending.extend(children.into_iter().rev());
            }
        }
    }
    found
}

/// The text of string literal `piece`.
/// `None` when escapes or a prefix hide it.
fn literal(piece: &str) -> Option<&str> {
    match piece.strip_prefix('r') {
        Some(raw) => raw.trim_matches('#').strip_prefix('"')?.strip_suffix('"'),
        None => piece
            .strip_prefix('"')?
            .strip_suffix('"')
            .filter(|text| !text.contains('\\')),
    }
}

/// The loads of code `tokens` spell.
/// A `use` may rename `include!`.
fn loads<'a>(tokens: &[Token<'a>]) -> Vec<Load<'a>> {
    let renamed = tokens.windows(3).filter_map(|window| match window {
        [Token::Text(INCLUDE), Token::Text("as"), Token::Text(name)] => Some(*name),
        _ => None,
    });
    let includes: Vec<&str> = std::iter::once(INCLUDE).chain(renamed).collect();
    let mut found = Vec::new();
    for at in 0..tokens.len() {
        match tokens.get(at..).unwrap_or_default() {
            [
                Token::Text(name),
                Token::Text("!"),
                Token::Text("(" | "[" | "{"),
                Token::Str(piece),
                ..,
            ] if includes.contains(name) => {
                found.push(Load {
                    is_include: true,
                    piece,
                });
            }
            [Token::Text("#"), Token::Text("["), ..] => {
                found.extend(path_loads(tokens, at.saturating_add(1)));
            }
            // Other tokens load nothing.
            _ => {}
        }
    }
    found
}

/// The `#[path]` loads of the attribute opened at `open`.
/// They count on a `mod` without a body.
fn path_loads<'a>(tokens: &[Token<'a>], open: usize) -> Vec<Load<'a>> {
    let Some(close) = closing(tokens, open) else {
        return Vec::new();
    };
    let body = tokens
        .get(open.saturating_add(1)..close)
        .unwrap_or_default();
    let after = tokens.get(close..).unwrap_or_default();
    let declared = after
        .iter()
        .position(|token| matches!(token, Token::Text("mod" | ";" | "{" | "}")));
    let declared = declared.and_then(|at| after.get(at..)).unwrap_or_default();
    if !matches!(declared, [Token::Text("mod"), _, Token::Text(";"), ..]) {
        return Vec::new();
    }
    let paths = attribute_paths(body).into_iter();
    paths
        .map(|piece| Load {
            is_include: false,
            piece,
        })
        .collect()
}

/// The paths attribute `body` sets, through `cfg_attr` too.
/// A value no literal spells counts as hidden.
fn attribute_paths<'a>(body: &[Token<'a>]) -> Vec<&'a str> {
    match body {
        [
            Token::Text("path"),
            Token::Text("="),
            Token::Str(piece) | Token::Text(piece),
            ..,
        ] => {
            vec![*piece]
        }
        [
            Token::Text("cfg_attr"),
            Token::Text("("),
            inner @ ..,
            Token::Text(")"),
        ] => {
            let rules = arguments(inner).into_iter().skip(1);
            rules.flat_map(attribute_paths).collect()
        }
        _ => Vec::new(),
    }
}

/// Where the bracket opened at `open` closes.
fn closing(tokens: &[Token<'_>], open: usize) -> Option<usize> {
    let mut depth = 0_usize;
    for (at, token) in tokens.iter().enumerate().skip(open) {
        match token {
            Token::Text("(" | "[" | "{") => depth = depth.saturating_add(1),
            Token::Text(")" | "]" | "}") => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(at);
                }
            }
            // Other tokens keep the depth.
            Token::Text(_) | Token::Str(_) => {}
        }
    }
    None
}

/// `tokens` split at the commas outside brackets.
fn arguments<'s, 'a>(tokens: &'s [Token<'a>]) -> Vec<&'s [Token<'a>]> {
    let mut parts = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0_usize;
    for (at, token) in tokens.iter().enumerate() {
        match token {
            Token::Text("(" | "[" | "{") => depth = depth.saturating_add(1),
            Token::Text(")" | "]" | "}") => depth = depth.saturating_sub(1),
            Token::Text(",") if depth == 0 => {
                parts.push(tokens.get(start..at).unwrap_or_default());
                start = at.saturating_add(1);
            }
            // Other tokens split nothing.
            Token::Text(_) | Token::Str(_) => {}
        }
    }
    parts.push(tokens.get(start..).unwrap_or_default());
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hidden loads Rust `source` spells.
    fn hidden(source: &str) -> Vec<String> {
        let tokens = tokens(source);
        let loads = loads(&tokens);
        let hidden = loads.iter().filter(|load| load.is_hidden());
        hidden.map(Load::spelled).collect()
    }

    // Any file a load names compiles as Rust.
    #[test]
    fn loads_of_files_not_named_rs_are_hidden() {
        let unix = "cfg_if::cfg_if! {\n    if #[cfg(unix)] {\n        \
                    #[path = \"unix.txt\"] mod imp;\n    }\n}\n";
        for (source, spelled) in [
            ("#[path = \"imp.txt\"]\nmod imp;\n", "#[path = \"imp.txt\"]"),
            (
                "#[cfg_attr(unix, path = \"imp.in\")]\npub(crate) mod imp;\n",
                "#[path = \"imp.in\"]",
            ),
            (unix, "#[path = \"unix.txt\"]"),
            ("#[path = \"a\\x2ers\"]\nmod a;\n", "#[path = \"a\\x2ers\"]"),
            ("include!(\"gen.in\");\n", "include!(\"gen.in\")"),
            (
                "fn f() -> u8 {\n    std::include![r\"gen.txt\"]\n}\n",
                "include!(r\"gen.txt\")",
            ),
            (
                "use std::include as code;\ncode!(\"gen.inc\");\n",
                "include!(\"gen.inc\")",
            ),
        ] {
            assert_eq!(hidden(source), [spelled], "{source}");
        }
    }

    // Rust modules, data and computed paths load no hidden code.
    #[test]
    fn rust_modules_and_data_reads_are_not_hidden() {
        for source in [
            "#[path = \"imp.rs\"]\nmod imp;\n",
            "#[path = \"dir\"]\nmod inline {}\n",
            "include!(concat!(env!(\"OUT_DIR\"), \"/gen.in\"));\n",
            "const DATA: &str = include_str!(\"data.txt\");\n",
            "const BLOB: &[u8] = include_bytes!(\"blob.bin\");\n",
            "#[derive(Template)]\n#[template(path = \"hello.html\")]\nstruct Hello;\n",
            "// include!(\"x.in\");\nconst TEXT: &str = \"include!(\\\"x.in\\\")\";\n",
        ] {
            assert!(hidden(source).is_empty(), "{source}");
        }
    }
}
