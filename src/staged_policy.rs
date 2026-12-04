//! The lint policy files a run reads.
//! Also what a staged commit changes in them.
//! Links, `extends`, references, imports and includes reach more.

use anyhow::Result;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use rustc_hash::{FxHashMap, FxHashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use crate::config_files::{self, Role};
use crate::index_view::{Base, Blobs, Entries, Loader};
use crate::rules::path_utils::normalize_lexical;
use crate::toolchain::ToolchainError;

/// How many references deep comply follows a policy file.
const REFERENCE_DEPTH: usize = 16;

/// The most files one closure holds.
const MEMBERS: usize = 10_000;

/// The most bytes comply reads of one disk policy file.
const DISK_READ_BYTES: u64 = 4 * 1024 * 1024;

/// The extensions of JavaScript and TypeScript modules.
const SCRIPT_EXTENSIONS: &[&str] = &["js", "mjs", "cjs", "ts", "mts", "cts"];

/// What a module specifier may leave out, in Node's order.
const MODULE_SUFFIXES: &[&str] = &[
    "",
    ".js",
    ".mjs",
    ".cjs",
    ".ts",
    ".mts",
    ".cts",
    ".json",
    "/index.js",
    "/index.mjs",
    "/index.cjs",
    "/index.ts",
];

/// The tsconfig keys that set its scope.
const TSCONFIG_SCOPE_KEYS: &[&str] = &["include", "exclude", "files", "extends", "references"];

/// Tsconfig compiler options that set its rigor.
/// The prefixed ones are listed apart.
/// comply reports no compiler diagnostic, so `skipLibCheck` changes nothing.
const TSCONFIG_RIGOR_KEYS: &[&str] = &["exactOptionalPropertyTypes", "checkJs", "allowJs"];

/// Prefixes of the tsconfig compiler options that set its rigor.
const TSCONFIG_RIGOR_PREFIXES: &[&str] = &["strict", "noImplicit", "noUnchecked"];

/// The package.json keys that configure a linter.
const PACKAGE_LINT_KEYS: &[&str] = &["eslintConfig", "eslintIgnore"];

/// The Cargo key naming the minimum Rust version.
const RUST_VERSION: &str = "rust-version";

/// How comply reads a policy file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Format {
    /// Any change sets the policy; it names no other file.
    Opaque,
    /// A `.gitignore` or an `.ignore`: only what it ignores counts.
    Ignore,
    /// A `Cargo.toml`: its lint sections, and its workspace.
    Cargo,
    /// A `package.json`: its lint keys, and what they extend.
    Package,
    /// A tsconfig: its rigor and scope, and what it extends.
    Tsconfig,
    /// An ESLint or oxlint config in JSON or YAML.
    LintData,
    /// A config module, with the modules it imports.
    Script,
    /// A cargo config, with the files it includes.
    CargoConfig,
}

impl Format {
    /// The format of the policy file at `path`.
    fn of(path: &Path) -> Self {
        if config_files::is_ignore_file(path) {
            Format::Ignore
        } else if config_files::is_named(path, "cargo.toml") {
            Format::Cargo
        } else if config_files::is_named(path, "package.json") {
            Format::Package
        } else if config_files::is_tsconfig(path) {
            Format::Tsconfig
        } else if is_script(path) {
            Format::Script
        } else if config_files::is_lint_data(path) {
            Format::LintData
        } else if config_files::is_cargo_config(path) {
            Format::CargoConfig
        } else {
            Format::Opaque
        }
    }

    /// The format of a module a lint config loads.
    fn of_module(path: &Path) -> Self {
        let name = config_files::lowercase_name(path);
        let is_data = [".json", ".jsonc", ".yaml", ".yml"]
            .iter()
            .any(|ext| name.ends_with(ext));
        if is_script(path) {
            Format::Script
        } else if is_data {
            Format::LintData
        } else {
            Format::Opaque
        }
    }

    /// Whether comply reads files of this format for references.
    fn has_references(self) -> bool {
        !matches!(self, Format::Opaque | Format::Ignore)
    }

    /// Whether only some sections of this format set the policy.
    fn is_sectioned(self) -> bool {
        matches!(self, Format::Cargo | Format::Package | Format::Tsconfig)
    }

    /// Whether every change to this format sets the policy.
    fn is_whole(self) -> bool {
        !self.is_sectioned() && self != Format::Ignore
    }

    /// The format judging a file reached as both formats.
    /// A whole read beats a partial one, whatever the order.
    fn stricter(self, other: Format) -> Format {
        match (self.is_whole(), other.is_whole()) {
            (true, false) => self,
            (false, true) => other,
            // Two whole reads judge the same bytes.
            (true, true) => self.max(other),
            // Two partial reads: only a whole read covers both.
            (false, false) if self != other => Format::Opaque,
            (false, false) => self,
        }
    }
}

/// Whether `path` is a JavaScript or TypeScript module.
fn is_script(path: &Path) -> bool {
    path.extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|ext| SCRIPT_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

/// How a policy file names another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Naming {
    /// A tsconfig `extends`.
    Extends,
    /// A tsconfig project reference, a file or its directory.
    Reference,
    /// A module an ESLint config extends or imports.
    Module,
    /// A Cargo `package.workspace` directory.
    Workspace,
    /// A file a cargo config includes, from its directory.
    Include,
}

/// The specifiers the policy file `bytes` holds, with kinds.
/// A file that does not parse names nothing.
fn specifiers(path: &Path, format: Format, bytes: &[u8]) -> Vec<(String, Naming, Format)> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    match format {
        Format::Opaque | Format::Ignore => Vec::new(),
        Format::Cargo => cargo_workspace(text)
            .map(|dir| (dir, Naming::Workspace, Format::Cargo))
            .into_iter()
            .collect(),
        Format::Tsconfig => tsconfig_specifiers(text),
        Format::Package => {
            let config = crate::project::parse_jsonc(text)
                .and_then(|parsed| parsed.get("eslintConfig").cloned());
            config
                .map(|config| lint_extends(&config))
                .unwrap_or_default()
        }
        Format::LintData => lint_data(text)
            .map(|config| lint_extends(&config))
            .unwrap_or_default(),
        Format::Script => script_specifiers(path, text)
            .into_iter()
            .map(|spec| {
                let format = Format::of_module(Path::new(&spec));
                (spec, Naming::Module, format)
            })
            .collect(),
        Format::CargoConfig => text
            .parse::<toml::Table>()
            .map(|config| {
                let names = crate::config_files::cargo_includes(&config).into_iter();
                names
                    .map(|name| (name.to_owned(), Naming::Include, Format::CargoConfig))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// The `package.workspace` of a `Cargo.toml`.
fn cargo_workspace(text: &str) -> Option<String> {
    let table: toml::Table = toml::from_str(text).ok()?;
    let workspace = table.get("package")?.get("workspace")?;
    workspace.as_str().map(str::to_owned)
}

/// What a tsconfig extends, then the projects it references.
fn tsconfig_specifiers(text: &str) -> Vec<(String, Naming, Format)> {
    let Some(parsed) = crate::project::parse_jsonc(text) else {
        return Vec::new();
    };
    let extends = strings_of(parsed.get("extends"))
        .into_iter()
        .map(|spec| (spec, Naming::Extends, Format::Tsconfig));
    let references = parsed
        .get("references")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|reference| reference.get("path")?.as_str())
        .map(|spec| (spec.to_owned(), Naming::Reference, Format::Tsconfig));
    extends.chain(references).collect()
}

/// An ESLint or oxlint config in JSON or YAML.
fn lint_data(text: &str) -> Option<serde_json::Value> {
    crate::project::parse_jsonc(text).or_else(|| serde_yaml::from_str(text).ok())
}

/// The modules a lint config and its overrides extend.
fn lint_extends(config: &serde_json::Value) -> Vec<(String, Naming, Format)> {
    let overrides = config
        .get("overrides")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten();
    std::iter::once(config)
        .chain(overrides)
        .flat_map(|section| strings_of(section.get("extends")))
        .map(|spec| {
            let format = Format::of_module(Path::new(&spec));
            (spec, Naming::Module, format)
        })
        .collect()
}

/// A string, or the strings of an array.
fn strings_of(value: Option<&serde_json::Value>) -> Vec<String> {
    match value {
        Some(serde_json::Value::String(one)) => vec![one.clone()],
        Some(serde_json::Value::Array(many)) => many
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// The modules a config module imports, exports from or requires.
fn script_specifiers(path: &Path, text: &str) -> Vec<String> {
    use oxc_ast::AstKind;
    use oxc_ast::ast::Expression;
    let allocator = oxc_allocator::Allocator::default();
    let source_type = crate::oxc_helpers::source_type_for_path(path);
    let parsed = oxc_parser::Parser::new(&allocator, text, source_type).parse();
    let semantic = oxc_semantic::SemanticBuilder::new()
        .build(&parsed.program)
        .semantic;
    let mut found = Vec::new();
    for node in semantic.nodes().iter() {
        let specifier = match node.kind() {
            AstKind::ImportDeclaration(import) => Some(import.source.value.as_str()),
            AstKind::ExportNamedDeclaration(export) => {
                export.source.as_ref().map(|source| source.value.as_str())
            }
            AstKind::ExportAllDeclaration(export) => Some(export.source.value.as_str()),
            AstKind::ImportExpression(import) => match &import.source {
                Expression::StringLiteral(literal) => Some(literal.value.as_str()),
                _ => None,
            },
            AstKind::CallExpression(call) => required(call),
            _ => None,
        };
        found.extend(specifier.map(str::to_owned));
    }
    found
}

/// The module a `require("…")` call names.
fn required<'a>(call: &'a oxc_ast::ast::CallExpression<'a>) -> Option<&'a str> {
    use oxc_ast::ast::{Argument, Expression};
    let Expression::Identifier(callee) = &call.callee else {
        return None;
    };
    let is_require = callee.name.as_str() == "require";
    match call.arguments.first() {
        Some(Argument::StringLiteral(literal)) if is_require => Some(literal.value.as_str()),
        _ => None,
    }
}

/// Where a specifier leads, from the directory `dir`.
enum Target {
    /// Paths it may name inside the repository, the likeliest first.
    Inside(Vec<PathBuf>),
    /// A path outside the repository.
    Outside,
    /// A package, resolved in `node_modules`.
    Package,
}

/// The file name a directory reference stands for.
const TSCONFIG_NAME: &str = "tsconfig.json";

/// The tsconfig section that holds compiler options.
const COMPILER_OPTIONS: &str = "compilerOptions";

/// Whether `spec` names a path, never a package.
/// Workspaces, references and includes always name paths.
fn names_path(spec: &str, naming: Naming) -> bool {
    let is_dotted =
        [".", ".."].contains(&spec) || spec.starts_with("./") || spec.starts_with("../");
    is_dotted
        || matches!(
            naming,
            Naming::Workspace | Naming::Reference | Naming::Include
        )
}

/// Where `spec`, named from `dir` as `naming` says, leads.
/// `dir` is relative to the repository root.
fn target_of(dir: &Path, spec: &str, naming: Naming) -> Target {
    let is_relative = names_path(spec, naming);
    if Path::new(spec).is_absolute() {
        return Target::Outside;
    }
    if !is_relative {
        return Target::Package;
    }
    let base = normalize_lexical(&dir.join(spec));
    if base.starts_with("..") {
        return Target::Outside;
    }
    let with = |suffix: &str| {
        let mut text = base.clone().into_os_string();
        text.push(suffix);
        PathBuf::from(text)
    };
    let candidates = match naming {
        Naming::Extends => vec![base.clone(), with(".json")],
        Naming::Reference => vec![base.clone(), base.join(TSCONFIG_NAME)],
        Naming::Module => MODULE_SUFFIXES.iter().map(|suffix| with(suffix)).collect(),
        Naming::Workspace => vec![base.join("Cargo.toml")],
        Naming::Include => vec![base.clone()],
    };
    Target::Inside(candidates)
}

/// The files of a tree, read through the run's loader.
struct TreeSide<'a> {
    /// The tree's entries, from the repository root.
    entries: &'a Entries,
    /// Loads the blobs a read misses.
    loader: &'a mut Loader,
    /// The blobs read so far.
    blobs: &'a mut Blobs,
}

impl TreeSide<'_> {
    /// Whether the tree holds a file or link at `path`.
    fn holds(&self, path: &Path) -> bool {
        self.entries
            .get(path)
            .is_some_and(|entry| entry.is_regular() || entry.is_link())
    }

    /// Whether the tree holds a link at `path`.
    fn is_link(&self, path: &Path) -> bool {
        self.entries
            .get(path)
            .is_some_and(crate::index_view::Entry::is_link)
    }

    /// The blobs at `paths`; a link's blob names its target.
    fn read(&mut self, paths: &[PathBuf]) -> Result<FxHashMap<PathBuf, Vec<u8>>> {
        let wanted: FxHashSet<String> = paths
            .iter()
            .filter_map(|path| self.entries.get(path))
            .map(|entry| entry.oid().to_owned())
            .filter(|oid| !self.blobs.contains_key(oid))
            .collect();
        let loaded = self.loader.load(&wanted)?;
        self.blobs.extend(loaded);
        let read = paths.iter().filter_map(|path| {
            let entry = self.entries.get(path)?;
            let blob = self.blobs.get(entry.oid())?;
            Some((path.clone(), blob.clone()))
        });
        Ok(read.collect())
    }
}

/// The policy files roots reach in a tree, with homes.
#[derive(Debug, Default)]
struct Closure {
    /// Each member and its format, from the repository root.
    formats: FxHashMap<PathBuf, Format>,
    /// The homes each member governs, as absolute directories.
    homes: FxHashMap<PathBuf, FxHashSet<PathBuf>>,
}

impl Closure {
    /// The members of the tree `side`, reached from `roots`.
    /// Each root comes with its home, an absolute directory.
    fn walk(side: &mut TreeSide<'_>, roots: &[(PathBuf, PathBuf)]) -> Result<Self> {
        let mut formats: FxHashMap<PathBuf, Format> = FxHashMap::default();
        let mut reaches: FxHashSet<(PathBuf, Format)> = FxHashSet::default();
        let mut edges: FxHashMap<PathBuf, Vec<PathBuf>> = FxHashMap::default();
        let mut frontier: Vec<(PathBuf, Format)> = Vec::new();
        for (root, _) in roots {
            let reach = (root.clone(), Format::of(root));
            note_format(&mut formats, root, reach.1);
            frontier.extend(reaches.insert(reach.clone()).then_some(reach));
        }
        for _ in 0..REFERENCE_DEPTH {
            let wanted: Vec<PathBuf> = frontier
                .iter()
                .filter(|(path, format)| side.is_link(path) || format.has_references())
                .map(|(path, _)| path.clone())
                .collect();
            let read = side.read(&wanted)?;
            let mut next = Vec::new();
            for (path, format) in std::mem::take(&mut frontier) {
                let Some(bytes) = read.get(&path) else {
                    continue;
                };
                let reached = references(side, &path, format, bytes);
                for (target, target_format) in &reached {
                    note_format(&mut formats, target, *target_format);
                    let reach = (target.clone(), *target_format);
                    next.extend(reaches.insert(reach.clone()).then_some(reach));
                }
                let targets = reached.into_iter().map(|(target, _)| target);
                edges.entry(path).or_default().extend(targets);
            }
            if formats.len() > MEMBERS {
                return Err(too_many());
            }
            frontier = next;
        }
        if !frontier.is_empty() {
            return Err(too_deep());
        }
        let mut closure = Closure {
            formats,
            ..Closure::default()
        };
        for (root, home) in roots {
            closure.govern(root, home, &edges);
        }
        Ok(closure)
    }

    /// Records that `root` and its reach govern `home`.
    fn govern(&mut self, root: &Path, home: &Path, edges: &FxHashMap<PathBuf, Vec<PathBuf>>) {
        let mut pending = vec![root.to_path_buf()];
        let mut seen: FxHashSet<PathBuf> = FxHashSet::default();
        while let Some(path) = pending.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            self.homes
                .entry(path.clone())
                .or_default()
                .insert(home.to_path_buf());
            pending.extend(edges.get(&path).into_iter().flatten().cloned());
        }
    }
}

/// Records that `path` was reached as `format`.
/// A file reached as two formats is read as both.
/// The stricter one judges it, whatever the order.
fn note_format(formats: &mut FxHashMap<PathBuf, Format>, path: &Path, format: Format) {
    formats
        .entry(path.to_path_buf())
        .and_modify(|known| *known = known.stricter(format))
        .or_insert(format);
}

/// More than `MEMBERS` policy files reference each other.
fn too_many() -> anyhow::Error {
    let what = format!(
        "policy files reference more than {MEMBERS} files, \
         so comply cannot tell which ones set the policy"
    );
    ToolchainError::Unusable { what }.into()
}

/// Policy files reference each other past `REFERENCE_DEPTH`.
fn too_deep() -> anyhow::Error {
    let what = format!(
        "policy files reference each other more than {REFERENCE_DEPTH} levels deep, \
         so comply cannot tell which ones set the policy"
    );
    ToolchainError::Unusable { what }.into()
}

/// What the file at `path` names in the tree `side`.
/// Its `bytes` say so.
/// The disk closure refuses what leaves the repository.
fn references(
    side: &TreeSide<'_>,
    path: &Path,
    format: Format,
    bytes: &[u8],
) -> Vec<(PathBuf, Format)> {
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    if side.is_link(path) {
        // A dangling or leaving link names no file here.
        return link_target(&dir, bytes)
            .filter(|target| side.holds(target))
            .map(|target| vec![(target, format)])
            .unwrap_or_default();
    }
    let mut reached = Vec::new();
    for (spec, naming, target_format) in specifiers(path, format, bytes) {
        match target_of(&dir, &spec, naming) {
            Target::Inside(candidates) => {
                let found = candidates
                    .into_iter()
                    .find(|candidate| side.holds(candidate));
                reached.extend(found.map(|target| (target, target_format)));
            }
            // The disk closure resolves packages and refuses escapes.
            Target::Outside | Target::Package => {}
        }
    }
    reached
}

/// Where a link in `dir` whose text is `bytes` leads.
/// `None` when it leaves the repository.
fn link_target(dir: &Path, bytes: &[u8]) -> Option<PathBuf> {
    let target = crate::index_view::path_of(bytes)?;
    if target.is_absolute() {
        return None;
    }
    let inside = normalize_lexical(&dir.join(target));
    (!inside.starts_with("..")).then_some(inside)
}

/// The policy files of `paths` whose home is among `dirs`.
/// Each comes with its home, an absolute directory.
fn roots_in(top: &Path, paths: &[PathBuf], dirs: &FxHashSet<PathBuf>) -> Vec<(PathBuf, PathBuf)> {
    paths
        .iter()
        .filter(|path| config_files::is_policy(path))
        .filter_map(|path| {
            let home = crate::files::config_home(&top.join(path))?.to_path_buf();
            dirs.contains(&home).then(|| (path.clone(), home))
        })
        .collect()
}

/// A policy file a tool reads, by its real path.
#[derive(Debug)]
struct DiskMember {
    /// How comply judges it: the stricter of `read_as`.
    format: Format,
    /// Each format it was reached as, read once each.
    read_as: Vec<Format>,
    /// What it names, parsed once per format.
    specs: Vec<(String, Naming, Format)>,
    /// Its parsed text, for a tsconfig.
    tsconfig: Option<serde_json::Value>,
    /// The files it names, by real path, in order.
    edges: Vec<(Naming, PathBuf)>,
    /// Specifiers that leave the repository.
    leaving: Vec<String>,
    /// The homes it governs, as absolute directories.
    homes: FxHashSet<PathBuf>,
}

impl DiskMember {
    /// Adds `other`, the same file read as another format.
    fn absorb(&mut self, other: DiskMember) {
        self.format = self.format.stricter(other.format);
        self.read_as.extend(other.read_as);
        for spec in other.specs {
            if !self.specs.contains(&spec) {
                self.specs.push(spec);
            }
        }
        if self.tsconfig.is_none() {
            self.tsconfig = other.tsconfig;
        }
    }
}

/// What a specifier leads to on disk.
enum Resolved {
    /// A file, as named and by its real path.
    Found(PathBuf, PathBuf),
    /// A path leaving the repository, outside any package.
    Leaving(String),
    /// A cargo include missing on disk, which cargo skips.
    Missing(PathBuf),
}

/// The policy files tools read on disk for some directories.
/// Each member counts by its real path: links decide nothing.
#[derive(Debug, Default)]
pub(crate) struct DiskClosure {
    /// The repository root, as git names it.
    top: PathBuf,
    /// The repository root, by its real path.
    real_top: PathBuf,
    /// Every member, inside the repository or in a package.
    members: FxHashMap<PathBuf, DiskMember>,
    /// The roots, by real path, with their homes.
    roots: Vec<(PathBuf, PathBuf)>,
    /// Links inside the repository on the way to a member.
    links: FxHashSet<PathBuf>,
    /// Directories bearing a config's name, from the repository root.
    named_dirs: Vec<PathBuf>,
    /// Cargo includes missing on disk, from the repository root.
    missing: FxHashSet<PathBuf>,
}

/// The policy files on disk that tools read for `dirs`.
/// Their roots sit in `dirs`; references lead on.
pub(crate) fn on_disk(top: &Path, dirs: &FxHashSet<PathBuf>) -> Result<DiskClosure> {
    let real_top = top.canonicalize().map_err(|error| {
        let what = format!(
            "comply cannot resolve the repository root {}: {error}",
            top.display()
        );
        anyhow::Error::from(ToolchainError::Unusable { what })
    })?;
    let mut closure = DiskClosure {
        top: top.to_path_buf(),
        real_top,
        ..DiskClosure::default()
    };
    let mut roots = Vec::new();
    for dir in dirs.iter().filter(|dir| dir.starts_with(top)) {
        let cargo_dir = dir.join(".cargo");
        let found =
            crate::files::read_dir_paths(dir).chain(crate::files::read_dir_paths(&cargo_dir));
        for path in found {
            let is_named =
                config_files::has_role(&path, Role::Decisive) && path.extension().is_some();
            let is_tool_read = config_files::has_role(&path, Role::ReadByTool);
            match (path.is_dir(), is_named, is_tool_read) {
                (true, true, _) => closure
                    .named_dirs
                    .extend(path.strip_prefix(top).ok().map(Path::to_path_buf)),
                (false, _, true) => roots.push((path, dir.clone())),
                // Other entries set no policy.
                _ => {}
            }
        }
    }
    closure.named_dirs.sort_unstable();
    closure.named_dirs.dedup();
    closure.walk(&roots)?;
    Ok(closure)
}

impl DiskClosure {
    /// Follows `roots`, each with its home, through what they name.
    fn walk(&mut self, roots: &[(PathBuf, PathBuf)]) -> Result<()> {
        let mut seen: FxHashSet<(PathBuf, PathBuf, Format)> = FxHashSet::default();
        let mut frontier: Vec<(PathBuf, PathBuf, Format)> = Vec::new();
        for (named, home) in roots {
            self.note_links(named);
            // A dangling link names no file.
            let Ok(real) = named.canonicalize() else {
                continue;
            };
            self.roots.push((real.clone(), home.clone()));
            let reach = (named.clone(), real, Format::of(named));
            frontier.extend(seen.insert(reach.clone()).then_some(reach));
        }
        for _ in 0..REFERENCE_DEPTH {
            let mut next = Vec::new();
            for (named, real, format) in std::mem::take(&mut frontier) {
                next.extend(self.visit(&named, &real, format, &mut seen)?);
            }
            // A missing include costs reads too.
            if self.members.len().saturating_add(self.missing.len()) > MEMBERS {
                return Err(too_many());
            }
            frontier = next;
        }
        if !frontier.is_empty() {
            return Err(too_deep());
        }
        let roots = self.roots.clone();
        for (root, home) in roots {
            self.govern(&root, &home);
        }
        Ok(())
    }

    /// Reads the member at `real`, reached as `named` in `format`.
    /// Returns the files it leads to, unreached so far.
    fn visit(
        &mut self,
        named: &Path,
        real: &Path,
        format: Format,
        seen: &mut FxHashSet<(PathBuf, PathBuf, Format)>,
    ) -> Result<Vec<(PathBuf, PathBuf, Format)>> {
        let is_read = self
            .members
            .get(real)
            .map(|member| member.read_as.contains(&format));
        match is_read {
            // Read as this format already.
            Some(true) => {}
            Some(false) => {
                let fresh = read_member(real, format)?;
                if let Some(member) = self.members.get_mut(real) {
                    member.absorb(fresh);
                }
            }
            None => {
                let member = read_member(real, format)?;
                self.members.insert(real.to_path_buf(), member);
            }
        }
        let specs = self
            .members
            .get(real)
            .map(|member| member.specs.clone())
            .unwrap_or_default();
        let mut next = Vec::new();
        let mut edges = Vec::new();
        let mut leaving = Vec::new();
        for (spec, naming, target_format) in specs {
            for resolved in self.resolve(named, real, &spec, naming) {
                match resolved {
                    Resolved::Found(target_named, target_real) => {
                        self.note_links(&target_named);
                        edges.push((naming, target_real.clone()));
                        let reach = (target_named, target_real, target_format);
                        next.extend(seen.insert(reach.clone()).then_some(reach));
                    }
                    Resolved::Leaving(spec) => leaving.push(spec),
                    Resolved::Missing(path) => self.note_missing(&path),
                }
            }
        }
        if let Some(member) = self.members.get_mut(real) {
            for edge in edges {
                if !member.edges.contains(&edge) {
                    member.edges.push(edge);
                }
            }
            member.leaving.extend(leaving);
        }
        Ok(next)
    }

    /// Where `spec`, named by `real` as `named`, leads on disk.
    /// Both directories count, and both readings of `..`.
    fn resolve(&self, named: &Path, real: &Path, spec: &str, naming: Naming) -> Vec<Resolved> {
        let mut dirs: Vec<&Path> = named.parent().into_iter().collect();
        if let Some(dir) = real.parent()
            && !dirs.contains(&dir)
        {
            dirs.push(dir);
        }
        let mut found = Vec::new();
        for dir in dirs {
            let groups = candidate_groups(dir, spec, naming);
            let Some(candidate) = groups.iter().find_map(|group| {
                group
                    .iter()
                    .find(|candidate| candidate.is_file() || normalize_lexical(candidate).is_file())
            }) else {
                let is_include = naming == Naming::Include;
                found.extend(
                    is_include.then(|| Resolved::Missing(normalize_lexical(&dir.join(spec)))),
                );
                continue;
            };
            for read in [candidate.clone(), normalize_lexical(candidate)] {
                let Ok(target) = read.canonicalize() else {
                    continue;
                };
                let resolved = if target.starts_with(&self.real_top) || self.is_packaged(&target) {
                    Resolved::Found(normalize_lexical(&read), target)
                } else {
                    Resolved::Leaving(spec.to_owned())
                };
                found.push(resolved);
            }
        }
        found
    }

    /// Whether `real` sits in a package, under a `node_modules`.
    fn is_packaged(&self, real: &Path) -> bool {
        let inside = real.strip_prefix(&self.real_top).unwrap_or(real);
        crate::index_view::is_package_path(inside)
    }

    /// The path of `real` from the repository root, outside packages.
    fn inside<'a>(&self, real: &'a Path) -> Option<&'a Path> {
        let inside = real.strip_prefix(&self.real_top).ok()?;
        (!self.is_packaged(real)).then_some(inside)
    }

    /// Notes the links inside the repository along `named`.
    fn note_links(&mut self, named: &Path) {
        let (top, below) = match named.strip_prefix(&self.top) {
            Ok(below) => (self.top.clone(), below),
            Err(_) => match named.strip_prefix(&self.real_top) {
                Ok(below) => (self.real_top.clone(), below),
                Err(_) => return,
            },
        };
        let mut path = top;
        let mut inside = PathBuf::new();
        for part in below.components() {
            if part.as_os_str() == "node_modules" {
                return;
            }
            path.push(part);
            inside.push(part);
            if path.symlink_metadata().is_ok_and(|meta| meta.is_symlink()) {
                self.links.insert(inside.clone());
            }
        }
    }

    /// Notes the include `path` inside the repository, missing on disk.
    fn note_missing(&mut self, path: &Path) {
        let inside = path
            .strip_prefix(&self.top)
            .or_else(|_| path.strip_prefix(&self.real_top));
        self.missing.extend(inside.ok().map(Path::to_path_buf));
    }

    /// Marks `home` as governed by `root` and its reach.
    fn govern(&mut self, root: &Path, home: &Path) {
        let mut pending = vec![root.to_path_buf()];
        let mut seen: FxHashSet<PathBuf> = FxHashSet::default();
        while let Some(path) = pending.pop() {
            let is_new = seen.insert(path.clone());
            let Some(member) = self.members.get_mut(&path).filter(|_| is_new) else {
                continue;
            };
            member.homes.insert(home.to_path_buf());
            pending.extend(member.edges.iter().map(|(_, target)| target.clone()));
        }
    }

    /// The members and links inside the repository, from its root.
    pub(crate) fn inside_paths(&self) -> Vec<PathBuf> {
        let members = self.members.keys().filter_map(|real| self.inside(real));
        let mut found: Vec<PathBuf> = members.map(Path::to_path_buf).collect();
        found.extend(self.links.iter().cloned());
        found.sort_unstable();
        found.dedup();
        found
    }

    /// The members inside the repository, with their format and homes.
    pub(crate) fn inside_members(
        &self,
    ) -> impl Iterator<Item = (PathBuf, Format, &FxHashSet<PathBuf>)> {
        self.members.iter().filter_map(|(real, member)| {
            let inside = self.inside(real)?;
            Some((inside.to_path_buf(), member.format, &member.homes))
        })
    }

    /// The specifiers that leave the repository, outside packages.
    pub(crate) fn leaving(&self) -> Vec<&str> {
        let mut found: Vec<&str> = self
            .members
            .values()
            .flat_map(|member| member.leaving.iter().map(String::as_str))
            .collect();
        found.sort_unstable();
        found.dedup();
        found
    }

    /// Directories that bear a config's name, from the repository root.
    pub(crate) fn named_dirs(&self) -> &[PathBuf] {
        &self.named_dirs
    }

    /// Cargo includes missing on disk, from the repository root.
    /// The judged revision may hold one cargo skips here.
    pub(crate) fn missing(&self) -> impl Iterator<Item = &PathBuf> {
        self.missing.iter()
    }

    /// Whether the member `inside` is a tsconfig.
    pub(crate) fn is_tsconfig(&self, inside: &Path) -> bool {
        self.members
            .get(&self.real_top.join(inside))
            .is_some_and(|member| member.format == Format::Tsconfig)
    }

    /// Why the untracked member `inside` may not set the policy.
    /// `None` when it neither narrows nor loosens what is tracked.
    /// `unindexed` holds every untracked member; `judged`, absolute paths.
    pub(crate) fn loosening(
        &self,
        inside: &Path,
        unindexed: &FxHashSet<PathBuf>,
        judged: &[PathBuf],
    ) -> Option<String> {
        let real = self.real_top.join(inside);
        let member = self.members.get(&real)?;
        if member.format != Format::Tsconfig {
            return Some("comply vouches for a generated tsconfig only".to_owned());
        }
        let untracked_target = member.edges.iter().find(|(_, target)| {
            self.inside(target)
                .is_some_and(|target| target != inside && unindexed.contains(target))
        });
        if let Some((_, target)) = untracked_target {
            let shown = target.strip_prefix(&self.real_top).unwrap_or(target);
            return Some(format!(
                "it leads to {}, which git does not track either",
                shown.display()
            ));
        }
        self.projects()
            .into_iter()
            .find_map(|(project, fallback, home)| {
                let with = self.precedence(&project, None);
                if !with.contains(&real) {
                    return None;
                }
                let cut = self.precedence(&project, Some(&real));
                let base = |key: &str| {
                    fallback
                        .as_ref()
                        .is_some_and(|chain| self.rigor(chain, key))
                };
                let mut seen = with.clone();
                seen.extend(fallback.iter().flatten().cloned());
                let loosened = rigor_keys(&self.members, &seen).into_iter().find(|key| {
                    let before = self.rigor(&cut, key) || (!self.sets(&cut, key) && base(key));
                    before && !self.rigor(&with, key)
                });
                if let Some(key) = loosened {
                    return Some(format!("it loosens `{key}`"));
                }
                let is_extended = project != real;
                let dropped = judged.iter().find(|file| {
                    let is_governed = file.ancestors().any(|dir| dir == home);
                    // A pattern comply cannot read counts as a drop.
                    let is_dropped = || {
                        let file = file.canonicalize().unwrap_or_else(|_| (*file).clone());
                        let root = project.parent().unwrap_or(&project);
                        let was_held = self.holds(&cut, root, &file).unwrap_or(true);
                        let is_held = self.holds(&with, root, &file).unwrap_or(false);
                        was_held && !is_held
                    };
                    is_extended && is_governed && is_dropped()
                });
                dropped
                    .map(|file| format!("it drops {} from the TypeScript program", file.display()))
            })
    }

    /// Each tsconfig project: the roots, then the projects they reference.
    /// A referenced one comes with its referrer's chain and home.
    fn projects(&self) -> Vec<(PathBuf, Option<Vec<PathBuf>>, PathBuf)> {
        let mut found: Vec<(PathBuf, Option<Vec<PathBuf>>, PathBuf)> = Vec::new();
        for (root, home) in &self.roots {
            let is_tsconfig = self
                .members
                .get(root)
                .is_some_and(|member| member.read_as.contains(&Format::Tsconfig));
            if !is_tsconfig {
                continue;
            }
            let chain = self.precedence(root, None);
            found.push((root.clone(), None, home.clone()));
            let referenced = chain
                .iter()
                .filter_map(|path| self.members.get(path))
                .flat_map(|member| member.edges.iter())
                .filter(|(naming, _)| *naming == Naming::Reference)
                .map(|(_, target)| (target.clone(), Some(chain.clone()), home.clone()));
            found.extend(referenced);
        }
        found
    }

    /// The configs of the project at `start`, the strongest first.
    /// `cut` leaves one config out, its own bases kept.
    fn precedence(&self, start: &Path, cut: Option<&Path>) -> Vec<PathBuf> {
        let mut order = Vec::new();
        let mut seen: FxHashSet<PathBuf> = FxHashSet::default();
        let mut pending = vec![start.to_path_buf()];
        while let Some(path) = pending.pop() {
            let is_new = seen.insert(path.clone());
            let Some(member) = self.members.get(&path).filter(|_| is_new) else {
                continue;
            };
            if Some(path.as_path()) != cut {
                order.push(path.clone());
            }
            // The last base overrides the earlier ones.
            let bases = member
                .edges
                .iter()
                .filter(|(naming, _)| *naming == Naming::Extends)
                .map(|(_, base)| base.clone());
            pending.extend(bases);
        }
        order
    }

    /// The first config of `chain` setting `key`, with options.
    fn setting<'a>(&'a self, chain: &[PathBuf], key: &str) -> Option<&'a serde_json::Value> {
        chain.iter().find_map(|path| {
            let options = self
                .members
                .get(path)?
                .tsconfig
                .as_ref()?
                .get(COMPILER_OPTIONS)?;
            options.get(key)
        })
    }

    /// Whether some config of `chain` sets the option `key`.
    fn sets(&self, chain: &[PathBuf], key: &str) -> bool {
        self.setting(chain, key).is_some()
    }

    /// Whether `chain` turns the rigor option `key` on.
    /// A strict-family option left unset follows `strict`.
    fn rigor(&self, chain: &[PathBuf], key: &str) -> bool {
        match self.setting(chain, key) {
            Some(value) => value.as_bool().unwrap_or(false),
            None if STRICT_FAMILY.contains(&key) => self
                .setting(chain, "strict")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            None => false,
        }
    }

    /// Whether the project `chain`, rooted in `root`, holds `file`.
    /// `None` when a pattern cannot be read.
    fn holds(&self, chain: &[PathBuf], root: &Path, file: &Path) -> Option<bool> {
        let scope = |key: &str| {
            chain.iter().find_map(|path| {
                let patterns = self.members.get(path)?.tsconfig.as_ref()?.get(key)?;
                let dir = path.parent()?.to_path_buf();
                Some((dir, strings_of(Some(patterns))))
            })
        };
        let files = scope("files");
        let listed = files.as_ref().is_some_and(|(dir, names)| {
            names
                .iter()
                .any(|name| normalize_lexical(&dir.join(name)) == file)
        });
        if listed {
            return Some(true);
        }
        let include = match (scope("include"), &files) {
            (Some(include), _) => include,
            (None, None) => (root.to_path_buf(), vec!["**/*".to_owned()]),
            (None, Some(_)) => return Some(false),
        };
        let exclude = scope("exclude").unwrap_or_else(|| {
            let defaults = ["node_modules", "bower_components", "jspm_packages"];
            (root.to_path_buf(), defaults.map(str::to_owned).to_vec())
        });
        let is_included = matches_any(&include, file, false)?;
        Some(is_included && !matches_any(&exclude, file, true)?)
    }
}

/// The strict-family options that follow `strict` when unset.
const STRICT_FAMILY: &[&str] = &[
    "strictNullChecks",
    "strictFunctionTypes",
    "strictBindCallApply",
    "strictPropertyInitialization",
    "strictBuiltinIteratorReturn",
    "noImplicitAny",
    "noImplicitThis",
    "useUnknownInCatchVariables",
    "alwaysStrict",
];

/// The rigor options the configs of `chain` set.
/// Setting `strict` brings its whole family.
fn rigor_keys(members: &FxHashMap<PathBuf, DiskMember>, chain: &[PathBuf]) -> Vec<String> {
    let mut keys: Vec<String> = chain
        .iter()
        .filter_map(|path| members.get(path)?.tsconfig.as_ref()?.get(COMPILER_OPTIONS))
        .filter_map(serde_json::Value::as_object)
        .flat_map(|options| options.keys())
        .filter(|key| is_rigor_key(key))
        .cloned()
        .collect();
    if keys.iter().any(|key| key == "strict") {
        keys.extend(STRICT_FAMILY.iter().map(|key| (*key).to_owned()));
    }
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Whether the compiler option `key` sets the tsconfig's rigor.
fn is_rigor_key(key: &str) -> bool {
    TSCONFIG_RIGOR_KEYS.contains(&key)
        || TSCONFIG_RIGOR_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

/// Whether a tsconfig pattern of `scope` matches `file`.
/// A last segment without dot or wildcard names a directory.
/// An excluded directory drops what it holds.
fn matches_any(scope: &(PathBuf, Vec<String>), file: &Path, is_exclude: bool) -> Option<bool> {
    let (dir, patterns) = scope;
    patterns.iter().try_fold(false, |is_found, pattern| {
        let joined = normalize_lexical(&dir.join(pattern));
        let last = joined
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let is_dir = !last.contains(['.', '*', '?']);
        let glob = if is_dir {
            joined.join("**").join("*")
        } else {
            joined
        };
        let glob = globset::GlobBuilder::new(&ts_wildcards_only(glob.to_str()?))
            .literal_separator(true)
            .build()
            .ok()?
            .compile_matcher();
        let is_match = if is_exclude {
            file.ancestors().any(|path| glob.is_match(path))
        } else {
            glob.is_match(file)
        };
        Some(is_found || is_match)
    })
}

/// `pattern` with only TypeScript's wildcards left special.
/// TypeScript reads `[slug]` and `{a,b}` as plain names.
fn ts_wildcards_only(pattern: &str) -> String {
    let mut escaped = String::with_capacity(pattern.len());
    for ch in pattern.chars() {
        if matches!(ch, '[' | ']' | '{' | '}') {
            escaped.extend(['[', ch, ']']);
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

/// The member at `real`, parsed when its format names files.
fn read_member(real: &Path, format: Format) -> Result<DiskMember> {
    let mut member = DiskMember {
        format,
        read_as: vec![format],
        specs: Vec::new(),
        tsconfig: None,
        edges: Vec::new(),
        leaving: Vec::new(),
        homes: FxHashSet::default(),
    };
    if !format.has_references() {
        return Ok(member);
    }
    let mut bytes = Vec::new();
    let opened = std::fs::File::open(real).map_err(|error| unreadable(real, &error))?;
    opened
        .take(DISK_READ_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| unreadable(real, &error))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > DISK_READ_BYTES {
        let what = format!(
            "the policy file {} holds more than {} MiB, past what comply reads",
            real.display(),
            DISK_READ_BYTES / (1024 * 1024)
        );
        return Err(ToolchainError::Unusable { what }.into());
    }
    member.specs = specifiers(real, format, &bytes);
    if format == Format::Tsconfig {
        member.tsconfig = std::str::from_utf8(&bytes)
            .ok()
            .and_then(crate::project::parse_jsonc);
    }
    Ok(member)
}

/// A policy file comply found but cannot read.
fn unreadable(path: &Path, error: &std::io::Error) -> anyhow::Error {
    let what = format!(
        "comply cannot read the policy file {}: {error}",
        path.display()
    );
    ToolchainError::Unusable { what }.into()
}

/// The paths `spec`, named from `dir`, may lead to.
/// Groups are tried in turn.
/// A package gives one group per `node_modules`.
fn candidate_groups(dir: &Path, spec: &str, naming: Naming) -> Vec<Vec<PathBuf>> {
    let is_relative = names_path(spec, naming) || Path::new(spec).is_absolute();
    let with = |base: &Path, suffix: &str| {
        let mut text = base.as_os_str().to_owned();
        text.push(suffix);
        PathBuf::from(text)
    };
    let group = |base: PathBuf| match naming {
        Naming::Extends => vec![base.clone(), with(&base, ".json"), base.join(TSCONFIG_NAME)],
        Naming::Reference => vec![base.clone(), base.join(TSCONFIG_NAME)],
        Naming::Module => MODULE_SUFFIXES
            .iter()
            .map(|suffix| with(&base, suffix))
            .collect(),
        Naming::Workspace => vec![base.join("Cargo.toml")],
        Naming::Include => vec![base],
    };
    if is_relative {
        return vec![group(dir.join(spec))];
    }
    dir.ancestors()
        .map(|above| group(above.join("node_modules").join(spec)))
        .collect()
}

/// The lint sections the policy file `blob` holds.
/// Text that does not parse gives `None`.
fn policy_of(format: Format, blob: &[u8]) -> Option<serde_json::Value> {
    let text = std::str::from_utf8(blob).ok()?;
    let mut kept = serde_json::Map::new();
    if format == Format::Cargo {
        let table: toml::Table = toml::from_str(text).ok()?;
        let workspace = table.get("workspace");
        let package = table.get("package");
        let shared = workspace.and_then(|value| value.get("package"));
        // The minimum Rust version gates clippy lints.
        let [own_version, shared_version] =
            [package, shared].map(|section| section.and_then(|value| value.get(RUST_VERSION)));
        for (key, value) in [
            ("lints", table.get("lints")),
            (
                "workspace.lints",
                workspace.and_then(|value| value.get("lints")),
            ),
            (
                "package.workspace",
                package.and_then(|value| value.get("workspace")),
            ),
            ("package.rust-version", own_version),
            ("workspace.package.rust-version", shared_version),
            ("profile", table.get("profile")),
            ("cargo-features", table.get("cargo-features")),
        ] {
            if let Some(value) = value {
                kept.insert(key.to_owned(), serde_json::to_value(value).ok()?);
            }
        }
        return Some(serde_json::Value::Object(kept));
    }
    let parsed = crate::project::parse_jsonc(text)?;
    if format == Format::Package {
        for key in PACKAGE_LINT_KEYS {
            if let Some(value) = parsed.get(key) {
                kept.insert((*key).to_owned(), value.clone());
            }
        }
        return Some(serde_json::Value::Object(kept));
    }
    for key in TSCONFIG_SCOPE_KEYS {
        if let Some(value) = parsed.get(key) {
            kept.insert((*key).to_owned(), value.clone());
        }
    }
    let options = parsed
        .get(COMPILER_OPTIONS)
        .and_then(|value| value.as_object());
    for (key, value) in options.into_iter().flatten() {
        if is_rigor_key(key) {
            kept.insert(format!("compilerOptions.{key}"), value.clone());
        }
    }
    Some(serde_json::Value::Object(kept))
}

/// One side of a staged commit: entries and blobs.
struct Tree<'a> {
    /// The entries, from the repository root.
    entries: &'a Entries,
    /// Their loaded blobs.
    blobs: &'a Blobs,
}

impl Tree<'_> {
    /// The blob at `path`, if this side holds a file.
    fn blob(&self, path: &Path) -> Option<&[u8]> {
        let entry = self.entries.get(path)?;
        self.blobs.get(entry.oid()).map(Vec::as_slice)
    }
}

/// Whether the policy of `path` differs between `sides`.
/// `sides` holds the index, then the base.
fn differs(top: &Path, path: &Path, format: Format, sides: [&Tree<'_>; 2]) -> bool {
    let [staged, committed] = sides;
    let is_unchanged = match (staged.entries.get(path), committed.entries.get(path)) {
        (Some(after), Some(before)) => after.is_same(before),
        // Absent from both sides, it changes nothing.
        (None, None) => true,
        // One side alone holds it.
        _ => false,
    };
    if is_unchanged {
        return false;
    }
    if format == Format::Ignore {
        return ignores_differ(top, path, sides);
    }
    if !format.is_sectioned() {
        return true;
    }
    let empty = || Some(serde_json::Value::Object(serde_json::Map::new()));
    let policy = |tree: &Tree<'_>| match tree.entries.get(path) {
        None => empty(),
        Some(_) => tree.blob(path).and_then(|blob| policy_of(format, blob)),
    };
    let after = policy(staged);
    after.is_none() || after != policy(committed)
}

/// Whether the ignore file at `path` ignores another indexed path.
/// Every path below its directory, on either side, counts.
fn ignores_differ(top: &Path, path: &Path, sides: [&Tree<'_>; 2]) -> bool {
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let home = top.join(&dir);
    let matchers = sides.map(|tree| ignore_matcher(&home, path, tree));
    let [Some(after), Some(before)] = matchers else {
        return true;
    };
    let [staged, committed] = sides;
    let below = staged
        .entries
        .iter()
        .chain(committed.entries.iter())
        .filter(|(below, entry)| !entry.is_gitlink() && below.starts_with(&dir))
        .map(|(below, _)| top.join(below));
    below.into_iter().any(|file| {
        let decisions = [&after, &before].map(|matcher| {
            let decision = matcher.matched_path_or_any_parents(&file, false);
            (decision.is_ignore(), decision.is_whitelist())
        });
        decisions[0] != decisions[1]
    })
}

/// The matcher of the ignore file `path` on one side.
/// An absent file ignores nothing.
/// A line that fails to parse is skipped.
/// Text that is not UTF-8 gives none.
fn ignore_matcher(home: &Path, path: &Path, tree: &Tree<'_>) -> Option<Gitignore> {
    let mut builder = GitignoreBuilder::new(home);
    if tree.entries.contains_key(path) {
        crate::index_view::add_ignore_text(&mut builder, None, tree.blob(path)?).ok()?;
    }
    builder.build().ok()
}

/// The lint policy a staged commit changes, against its base.
#[derive(Debug)]
pub(crate) struct StagedPolicy {
    /// The repository root.
    top: PathBuf,
    /// The changed policy files, as absolute paths, with their homes.
    changes: Vec<(PathBuf, FxHashSet<PathBuf>)>,
    /// What the commit starts from, in words.
    base: String,
}

impl StagedPolicy {
    /// What the index changes in the policy of `judged` files.
    /// `judged` holds absolute paths; `blobs` keeps the index blobs read.
    /// `disk` adds what tools reach, packages and links included.
    pub(crate) fn of(
        top: &Path,
        entries: &Entries,
        judged: &[PathBuf],
        disk: &DiskClosure,
        loader: &mut Loader,
        blobs: &mut Blobs,
    ) -> Result<Self> {
        let base = crate::index_view::base_of(top)?;
        let base_entries = match &base {
            Base::Head(sha) => crate::index_view::tree(top, sha)?,
            Base::Orphan(_) | Base::Empty => Entries::default(),
        };
        let dirs = crate::files::dirs_above(judged);
        let staged_paths: Vec<PathBuf> = entries.keys().cloned().collect();
        let committed_paths: Vec<PathBuf> = base_entries.keys().cloned().collect();
        let staged_roots = roots_in(top, &staged_paths, &dirs);
        let committed_roots = roots_in(top, &committed_paths, &dirs);
        let mut base_blobs = Blobs::default();
        let mut staged_side = TreeSide {
            entries,
            loader: &mut *loader,
            blobs: &mut *blobs,
        };
        let staged = Closure::walk(&mut staged_side, &staged_roots)?;
        let mut committed_side = TreeSide {
            entries: &base_entries,
            loader: &mut *loader,
            blobs: &mut base_blobs,
        };
        let committed = Closure::walk(&mut committed_side, &committed_roots)?;
        let mut members: FxHashMap<PathBuf, (Format, FxHashSet<PathBuf>)> = FxHashMap::default();
        for closure in [&staged, &committed] {
            for (path, homes) in &closure.homes {
                let format = closure.formats.get(path).copied().unwrap_or(Format::Opaque);
                let member = members
                    .entry(path.clone())
                    .or_insert_with(|| (format, FxHashSet::default()));
                member.0 = member.0.stricter(format);
                member.1.extend(homes.iter().cloned());
            }
        }
        for (path, format, homes) in disk.inside_members() {
            let member = members
                .entry(path)
                .or_insert_with(|| (format, FxHashSet::default()));
            member.0 = member.0.stricter(format);
            member.1.extend(homes.iter().cloned());
        }
        let all_homes: FxHashSet<PathBuf> = dirs.iter().cloned().collect();
        for link in &disk.links {
            let member = members
                .entry(link.clone())
                .or_insert_with(|| (Format::Opaque, FxHashSet::default()));
            member.0 = member.0.stricter(Format::Opaque);
            member.1.extend(all_homes.iter().cloned());
        }
        let mut changes = Vec::new();
        if base != Base::Empty {
            let compared: Vec<PathBuf> = members
                .iter()
                .filter(|(_, (format, _))| format.is_sectioned() || *format == Format::Ignore)
                .map(|(path, _)| path.clone())
                .collect();
            let mut staged_side = TreeSide {
                entries,
                loader: &mut *loader,
                blobs: &mut *blobs,
            };
            staged_side.read(&compared)?;
            let mut committed_side = TreeSide {
                entries: &base_entries,
                loader: &mut *loader,
                blobs: &mut base_blobs,
            };
            committed_side.read(&compared)?;
            let staged_tree = Tree {
                entries,
                blobs: &*blobs,
            };
            let committed_tree = Tree {
                entries: &base_entries,
                blobs: &base_blobs,
            };
            for (path, (format, homes)) in members {
                if differs(top, &path, format, [&staged_tree, &committed_tree]) {
                    changes.push((top.join(path), homes));
                }
            }
        }
        changes.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        Ok(Self {
            top: top.to_path_buf(),
            changes,
            base: base.describe(),
        })
    }

    /// Refuses a commit changing the policy of its own files.
    /// The config change goes alone, then the files.
    pub(crate) fn refuse(&self, listed: &[PathBuf]) -> Result<()> {
        let changed: FxHashSet<&Path> = self
            .changes
            .iter()
            .map(|(path, _)| path.as_path())
            .collect();
        let judged: Vec<PathBuf> = listed
            .iter()
            .filter(|path| !changed.contains(path.as_path()))
            .cloned()
            .collect();
        let dirs = crate::files::dirs_above(&judged);
        let found: Vec<&Path> = self
            .changes
            .iter()
            .filter(|(_, homes)| homes.iter().any(|home| dirs.contains(home)))
            .map(|(path, _)| path.strip_prefix(&self.top).unwrap_or(path))
            .collect();
        if found.is_empty() {
            return Ok(());
        }
        let what = format!(
            "these file(s) set the lint policy and differ from {}, and this commit also \
             holds files they govern:{}\nA policy change must not judge its own files: \
             commit the config change alone, then the rest",
            self.base,
            crate::toolchain::named_paths(&found, crate::toolchain::NAMED_FILES)
        );
        Err(ToolchainError::Unusable { what }.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lint_sections_of_a_manifest_are_policy() {
        let cargo = policy_of(Format::Cargo, b"[package]\nname = \"a\"\n").expect("parses");
        let more = b"[package]\nname = \"a\"\n[dependencies]\nb = \"1\"\n";
        assert_eq!(policy_of(Format::Cargo, more), Some(cargo.clone()));
        let lints = b"[package]\nname = \"a\"\n[lints.clippy]\nall = \"allow\"\n";
        assert_ne!(policy_of(Format::Cargo, lints), Some(cargo.clone()));
        let moved = b"[package]\nname = \"a\"\nworkspace = \"../ws\"\n";
        assert_ne!(policy_of(Format::Cargo, moved), Some(cargo.clone()));
        // The minimum Rust version gates clippy lints.
        let released = b"[package]\nname = \"a\"\nversion = \"2.0.0\"\n";
        assert_eq!(policy_of(Format::Cargo, released), Some(cargo.clone()));
        let lowered = b"[package]\nname = \"a\"\nrust-version = \"1.56\"\n";
        assert_ne!(policy_of(Format::Cargo, lowered), Some(cargo.clone()));
        let shared = b"[package]\nname = \"a\"\n[workspace.package]\nrust-version = \"1.56\"\n";
        assert_ne!(policy_of(Format::Cargo, shared), Some(cargo.clone()));
        // A profile sets what cargo compiles, and how.
        let profiled = b"[package]\nname = \"a\"\n[profile.dev]\nopt-level = 1\n";
        assert_ne!(policy_of(Format::Cargo, profiled), Some(cargo));
        let strict = br#"{"compilerOptions": {"strict": true, "baseUrl": "."}}"#;
        let aliased = br#"{"compilerOptions": {"strict": true, "paths": {"@/*": ["x"]}}}"#;
        assert_eq!(
            policy_of(Format::Tsconfig, strict),
            policy_of(Format::Tsconfig, aliased)
        );
        let loose = br#"{"compilerOptions": {"strict": false}}"#;
        assert_ne!(
            policy_of(Format::Tsconfig, strict),
            policy_of(Format::Tsconfig, loose)
        );
        let bumped = br#"{"name": "a", "version": "2.0.0"}"#;
        let linted = br#"{"name": "a", "eslintConfig": {"rules": {}}}"#;
        assert_ne!(
            policy_of(Format::Package, bumped),
            policy_of(Format::Package, linted)
        );
    }

    #[test]
    fn formats_follow_names_whatever_their_case() {
        let cases = [
            ("comply.toml", Format::Opaque),
            ("sub/.gitignore", Format::Ignore),
            ("CARGO.toml", Format::Cargo),
            ("web/TSConfig.app.json", Format::Tsconfig),
            ("eslint.config.mjs", Format::Script),
            (".eslintrc", Format::LintData),
            (".oxlintrc.json", Format::LintData),
            (".eslintrc.cjs", Format::Script),
            (".cargo/CONFIG.toml", Format::CargoConfig),
            ("sub/.cargo/config", Format::CargoConfig),
            ("config.toml", Format::Opaque),
        ];
        for (path, format) in cases {
            assert_eq!(Format::of(Path::new(path)), format, "{path}");
        }
    }

    #[test]
    fn configs_name_the_files_they_read() {
        let tsconfig =
            br#"{"extends": ["./base", "@org/tsconfig"], "references": [{"path": "../lib"}]}"#;
        let found = specifiers(Path::new("web/tsconfig.json"), Format::Tsconfig, tsconfig);
        let specs: Vec<&str> = found.iter().map(|(spec, _, _)| spec.as_str()).collect();
        assert_eq!(specs, ["./base", "@org/tsconfig", "../lib"]);
        let script = b"import a from './rules.js';\nconst b = require('../shared.cjs');\n\
                       export * from './more';\nconst c = await import('./late.mjs');\n";
        let found = specifiers(Path::new("eslint.config.mjs"), Format::Script, script);
        let specs: Vec<&str> = found.iter().map(|(spec, _, _)| spec.as_str()).collect();
        assert_eq!(
            specs,
            ["./rules.js", "../shared.cjs", "./more", "./late.mjs"]
        );
        let yaml = b"extends:\n  - ./base.yaml\noverrides:\n  - extends: ./tests.js\n";
        let found = specifiers(Path::new(".eslintrc.yaml"), Format::LintData, yaml);
        let formats: Vec<Format> = found.iter().map(|(_, _, format)| *format).collect();
        assert_eq!(formats, [Format::LintData, Format::Script]);
        let cargo = b"[package]\nname = \"a\"\nworkspace = \"../ws\"\n";
        let found = specifiers(Path::new("crates/a/Cargo.toml"), Format::Cargo, cargo);
        assert_eq!(
            found.first().map(|(spec, _, _)| spec.as_str()),
            Some("../ws")
        );
        let config = b"include = [\"a.toml\", { path = \"b.toml\", optional = true }, \"c.txt\"]\n";
        let found = specifiers(Path::new(".cargo/config.toml"), Format::CargoConfig, config);
        let specs: Vec<&str> = found.iter().map(|(spec, _, _)| spec.as_str()).collect();
        assert_eq!(specs, ["a.toml", "b.toml", "c.txt"]);
        let config = b"include = \"env.toml\"\n";
        let found = specifiers(Path::new(".cargo/config.toml"), Format::CargoConfig, config);
        let specs: Vec<&str> = found.iter().map(|(spec, _, _)| spec.as_str()).collect();
        assert_eq!(specs, ["env.toml"]);
    }

    // A tsconfig base reached through a link is read whole.
    // So it is judged whole, whatever the roots' order.
    #[cfg(unix)]
    #[test]
    fn a_member_reached_as_two_formats_is_judged_by_the_stricter() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let top = dir.path().canonicalize().expect("resolved");
        crate::files::git_init(&top);
        let config = r#"{"extends": "./base.json"}"#;
        std::fs::write(top.join("tsconfig.json"), config).expect("written");
        std::fs::write(top.join("base.json"), "{}").expect("written");
        std::os::unix::fs::symlink("base.json", top.join("l.json")).expect("linked");
        let added = crate::files::test_git()
            .current_dir(&top)
            .args(["add", "."])
            .status();
        assert!(added.is_ok_and(|status| status.success()), "git add");
        let entries = crate::index_view::entries(&top).expect("entries");
        let tsconfig = (PathBuf::from("tsconfig.json"), top.clone());
        let link = (PathBuf::from("l.json"), top.clone());
        for roots in [[tsconfig.clone(), link.clone()], [link, tsconfig]] {
            let mut loader = Loader::new(&top);
            let mut blobs = Blobs::default();
            let mut side = TreeSide {
                entries: &entries,
                loader: &mut loader,
                blobs: &mut blobs,
            };
            let closure = Closure::walk(&mut side, &roots).expect("walks");
            let format = closure.formats.get(Path::new("base.json"));
            assert_eq!(format, Some(&Format::Opaque), "{roots:?}");
        }
    }

    // Includes missing on disk count toward the member cap.
    #[test]
    fn missing_includes_count_toward_the_member_cap() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let top = dir.path().canonicalize().expect("resolved");
        std::fs::create_dir_all(top.join(".cargo")).expect("created");
        let names: Vec<String> = (0..=MEMBERS).map(|n| format!("\"a{n}.toml\"")).collect();
        let config = format!("include = [{}]\n", names.join(", "));
        std::fs::write(top.join(".cargo/config.toml"), config).expect("written");
        let dirs = FxHashSet::from_iter([top.clone()]);
        let error = on_disk(&top, &dirs).expect_err("refused");
        let cap = format!("more than {MEMBERS} files");
        assert!(error.to_string().contains(&cap), "{error}");
    }

    // A whole read beats a partial one.
    // Two different partial reads give a whole one.
    #[test]
    fn the_stricter_format_wins_in_either_order() {
        let cases = [
            (Format::Tsconfig, Format::LintData, Format::LintData),
            (Format::Ignore, Format::Opaque, Format::Opaque),
            (Format::Tsconfig, Format::Package, Format::Opaque),
            (Format::Opaque, Format::Script, Format::Script),
            (Format::Cargo, Format::Cargo, Format::Cargo),
        ];
        for (one, other, judged) in cases {
            assert_eq!(one.stricter(other), judged, "{one:?} {other:?}");
            assert_eq!(other.stricter(one), judged, "{other:?} {one:?}");
        }
    }

    #[test]
    fn targets_resolve_inside_outside_or_to_a_package() {
        let dir = Path::new("web");
        let Target::Inside(candidates) = target_of(dir, "../base", Naming::Extends) else {
            panic!("inside");
        };
        assert_eq!(
            candidates,
            [PathBuf::from("base"), PathBuf::from("base.json")]
        );
        for escape in ["../../x.json", "../../../x.json"] {
            let target = target_of(dir, escape, Naming::Extends);
            assert!(matches!(target, Target::Outside), "{escape}");
        }
        assert!(matches!(
            target_of(dir, "/etc/x.json", Naming::Extends),
            Target::Outside
        ));
        assert!(matches!(
            target_of(dir, "@org/tsconfig", Naming::Extends),
            Target::Package
        ));
        let Target::Inside(included) = target_of(Path::new(".cargo"), "env.toml", Naming::Include)
        else {
            panic!("inside");
        };
        assert_eq!(included, [PathBuf::from(".cargo/env.toml")]);
    }

    // Named directories come sorted, never in hash order.
    #[test]
    fn named_dirs_come_sorted() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let top = dir.path().canonicalize().expect("resolved");
        let names: Vec<PathBuf> = (0..8)
            .map(|at| PathBuf::from(format!("d{at}/tsconfig.json")))
            .collect();
        for name in &names {
            std::fs::create_dir_all(top.join(name)).expect("created");
        }
        let parents = names.iter().filter_map(|name| name.parent());
        let dirs = parents.map(|parent| top.join(parent)).collect();
        let closure = on_disk(&top, &dirs).expect("walks");
        assert_eq!(closure.named_dirs(), names.as_slice());
    }

    // Two files, each the other's reference, still end the walk.
    // Links count by their real path, and as links.
    #[test]
    fn a_disk_closure_follows_links_and_extends_once() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let top = dir.path().canonicalize().expect("resolved");
        std::fs::create_dir_all(top.join("web")).expect("created");
        std::fs::create_dir_all(top.join("config")).expect("created");
        std::fs::write(top.join("config/x.toml"), "").expect("written");
        std::fs::write(
            top.join("base.json"),
            r#"{"extends": "./web/tsconfig.json"}"#,
        )
        .expect("written");
        std::fs::write(top.join("web/tsconfig.json"), r#"{"extends": "../base"}"#)
            .expect("written");
        std::os::unix::fs::symlink("config/x.toml", top.join("clippy.toml")).expect("linked");
        std::fs::create_dir_all(top.join("web/.env.example")).expect("created");
        let dirs = FxHashSet::from_iter([top.join("web"), top.clone()]);
        let closure = on_disk(&top, &dirs).expect("walks");
        let expected = [
            "base.json",
            "clippy.toml",
            "config/x.toml",
            "web/tsconfig.json",
        ];
        assert_eq!(closure.inside_paths(), expected.map(PathBuf::from));
        assert_eq!(closure.named_dirs(), [PathBuf::from("web/.env.example")]);
    }

    // Cargo reads included files, and skips a missing optional one.
    #[test]
    fn a_disk_closure_follows_cargo_includes() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let top = dir.path().canonicalize().expect("resolved");
        std::fs::create_dir_all(top.join(".cargo")).expect("created");
        let config = "include = [\"env.toml\", { path = \"gone.toml\", optional = true }]\n";
        std::fs::write(top.join(".cargo/config.toml"), config).expect("written");
        std::fs::write(top.join(".cargo/env.toml"), "[env]\n").expect("written");
        let dirs = FxHashSet::from_iter([top.clone()]);
        let closure = on_disk(&top, &dirs).expect("walks");
        let expected = [".cargo/config.toml", ".cargo/env.toml"];
        assert_eq!(closure.inside_paths(), expected.map(PathBuf::from));
        let missing: Vec<&PathBuf> = closure.missing().collect();
        assert_eq!(missing, [&PathBuf::from(".cargo/gone.toml")]);
    }

    // A package link into the repository counts by real path.
    // So does `..` behind a link, read both ways.
    #[test]
    fn a_disk_closure_reads_packages_and_dots_by_real_path() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let top = dir.path().canonicalize().expect("resolved");
        let elsewhere = tempfile::TempDir::new().expect("a directory");
        let away = elsewhere.path().canonicalize().expect("resolved");
        std::fs::create_dir_all(top.join("packages/tsconfig")).expect("created");
        std::fs::create_dir_all(top.join("node_modules/@org")).expect("created");
        std::fs::create_dir_all(away.join("a")).expect("created");
        std::fs::write(top.join("packages/tsconfig/base.json"), "{}").expect("written");
        std::fs::write(away.join("loose.json"), "{}").expect("written");
        std::os::unix::fs::symlink(
            "../../packages/tsconfig",
            top.join("node_modules/@org/tsconfig"),
        )
        .expect("linked");
        std::os::unix::fs::symlink(away.join("a"), top.join("node_modules/l")).expect("linked");
        let tsconfig =
            r#"{"extends": ["@org/tsconfig/base.json", "./node_modules/l/../loose.json"]}"#;
        std::fs::write(top.join("tsconfig.json"), tsconfig).expect("written");
        let dirs = FxHashSet::from_iter([top.clone()]);
        let closure = on_disk(&top, &dirs).expect("walks");
        let expected = ["packages/tsconfig/base.json", "tsconfig.json"];
        assert_eq!(closure.inside_paths(), expected.map(PathBuf::from));
        assert_eq!(closure.leaving(), ["./node_modules/l/../loose.json"]);
    }

    // A generated base may add strictness, never take it away.
    // Nor may it drop a judged file from the program.
    #[test]
    fn a_generated_base_may_tighten_but_not_loosen() {
        let dir = tempfile::TempDir::new().expect("a directory");
        let top = dir.path().canonicalize().expect("resolved");
        std::fs::create_dir_all(top.join(".nuxt")).expect("created");
        std::fs::create_dir_all(top.join("src")).expect("created");
        std::fs::create_dir_all(top.join("src/[slug]")).expect("created");
        std::fs::write(top.join("src/a.ts"), "").expect("written");
        std::fs::write(top.join("src/[slug]/page.ts"), "").expect("written");
        let judged = [top.join("src/a.ts"), top.join("src/[slug]/page.ts")];
        let dirs = FxHashSet::from_iter([top.join("src"), top.join("src/[slug]"), top.clone()]);
        let cases = [
            (
                r#"{"compilerOptions": {"strict": true, "skipLibCheck": true}, "include": ["../src"]}"#,
                None,
            ),
            (
                r#"{"compilerOptions": {"strict": false}}"#,
                Some("it loosens"),
            ),
            (
                r#"{"compilerOptions": {"noImplicitAny": false}}"#,
                Some("it loosens `noImplicitAny`"),
            ),
            (r#"{"exclude": ["../src"]}"#, Some("it drops")),
            (r#"{"exclude": ["../src/[slug]"]}"#, Some("it drops")),
        ];
        std::fs::write(
            top.join("tsconfig.json"),
            r#"{"extends": "./.nuxt/tsconfig.json"}"#,
        )
        .expect("written");
        let base = r#"{"compilerOptions": {"strict": true}}"#;
        std::fs::write(top.join("tsconfig.base.json"), base).expect("written");
        let generated = PathBuf::from(".nuxt/tsconfig.json");
        let unindexed = FxHashSet::from_iter([generated.clone()]);
        for (text, expected) in cases {
            // The generated file extends the tracked base.
            let text = text.replacen('{', r#"{"extends": "../tsconfig.base.json", "#, 1);
            std::fs::write(top.join(&generated), &text).expect("written");
            let closure = on_disk(&top, &dirs).expect("walks");
            let why = closure.loosening(&generated, &unindexed, &judged);
            match expected {
                None => assert_eq!(why, None, "{text}"),
                Some(start) => assert!(why.is_some_and(|why| why.starts_with(start)), "{text}"),
            }
        }
    }
}
