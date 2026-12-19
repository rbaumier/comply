//! Project configuration loaded from `comply.toml`.
//!
//! Lookup order at startup:
//!   1. Walk up from the scanned files' directory, made absolute against
//!      the current working directory, looking for the nearest
//!      `comply.toml`.
//!   2. If found, parse it and merge the user's overrides on top of
//!      the hardcoded defaults from `defaults::build_default_config`.
//!   3. If not found, use defaults verbatim.
//!
//! Public API for the rest of the codebase:
//!   - `Config::load_from(start_dir)` — entry point used by `main` and the LSP
//!   - `Config::default()` — defaults only, used by tests
//!   - `Config::is_rule_enabled(rule_id, file_path)` — combine global
//!     `disabled = true` with per-glob `disable = [...]` overrides.
//!     Their globs are relative to the `comply.toml` directory.
//!   - `Config::threshold(rule_id, key)` — typed threshold accessor
//!     used by every rule that has a knob (panics if the key is not
//!     declared in `src/config/defaults.toml`)
//!   - `Config::print_default_toml()` — pretty-print the defaults so
//!     `comply config init` can dump them to disk

mod defaults;
mod schema;

pub use schema::{ComplyToml, RuleConfig};

/// Process-wide default config used by `CheckCtx::for_test` so unit
/// tests don't have to construct one. Initialized lazily on first use.
/// Test-only — production code threads a real `Config` through `engine`.
#[cfg(test)]
pub fn default_static_config() -> &'static Config {
    use std::sync::OnceLock;
    static DEFAULT: OnceLock<Config> = OnceLock::new();
    DEFAULT.get_or_init(Config::default)
}

use anyhow::{Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::path::{Path, PathBuf};

use crate::files::Language;

type LangConfigMap = FxHashMap<String, FxHashMap<Language, FxHashMap<String, toml::Value>>>;

/// File name we look for. Always lowercase, never `.comply.toml`
/// (no dot prefix) so it shows up in default file listings.
pub const CONFIG_FILE_NAME: &str = "comply.toml";

/// Resolved configuration: defaults merged with the user's `comply.toml`,
/// plus a precompiled glob matcher for the per-path overrides.
#[derive(Debug)]
pub struct Config {
    raw: ComplyToml,
    /// Compiled globs in the order they appear in the TOML. Each
    /// `disable_lists[i]` is the rule-id list to silence when the
    /// matcher's i-th glob fires for a path.
    glob_matcher: GlobSet,
    disable_lists: Vec<Vec<String>>,
    /// Per-language config extracted from qualified rule keys like
    /// `[rules."id-length.ts"]` or `[rules."id-length.{ts,rs}"]`.
    /// Keyed by `base_rule_id -> Language -> key -> value`.
    lang_config: LangConfigMap,
    /// Directory of the loaded `comply.toml`, `None` on defaults.
    dir: Option<PathBuf>,
    /// Anchors `[overrides]` globs at the `comply.toml` directory.
    glob_space: GlobSpace,
}

/// Maps linted paths into `[overrides]` glob space.
/// Everything resolves once, at load.
/// `is_rule_enabled` runs per rule and per file.
/// A syscall there multiplies into millions per scan.
#[derive(Debug, Default)]
struct GlobSpace {
    /// The config directory as spelled, plus its canonical form.
    /// The walker emits spelled paths.
    /// The import index and clippy emit canonical ones.
    /// Empty on defaults: every path then matches as spelled.
    roots: Vec<PathBuf>,
    /// The cwd at load, which relative paths are spelled against.
    cwd: PathBuf,
    /// The cwd is the config directory: relative paths need no mapping.
    is_cwd_root: bool,
}

impl GlobSpace {
    fn new(dir: &Path, cwd: PathBuf) -> Self {
        let mut roots = vec![dir.to_path_buf()];
        if let Ok(canonical) = dir.canonicalize()
            && canonical != dir
        {
            roots.push(canonical);
        }
        let is_cwd_root = roots.contains(&cwd);
        Self {
            roots,
            cwd,
            is_cwd_root,
        }
    }

    fn strip_root<'p>(&self, abs: &'p Path) -> Option<&'p Path> {
        self.roots
            .iter()
            .find_map(|root| abs.strip_prefix(root).ok())
    }

    /// `path` relative to the config directory.
    /// A path outside it matches as spelled.
    /// Patterns like `**/x/**` keep working.
    fn relativize<'p>(&self, path: &'p Path) -> Cow<'p, Path> {
        let path = path.strip_prefix("./").unwrap_or(path);
        if path.is_absolute() {
            return Cow::Borrowed(self.strip_root(path).unwrap_or(path));
        }
        if self.is_cwd_root || self.roots.is_empty() {
            return Cow::Borrowed(path);
        }
        match self.strip_root(&self.cwd.join(path)) {
            Some(relative) => Cow::Owned(relative.to_path_buf()),
            None => Cow::Borrowed(path),
        }
    }
}

/// Rule gate for one file.
/// Its `[overrides]` globs resolve once.
#[derive(Debug)]
pub struct PathRules<'c> {
    config: &'c Config,
    matched: Vec<usize>,
}

impl PathRules<'_> {
    /// Same answer as `Config::is_rule_enabled` for this file.
    #[must_use]
    pub fn is_enabled(&self, rule_id: &str) -> bool {
        if self.config.is_rule_globally_disabled(rule_id) {
            return false;
        }
        !self
            .matched
            .iter()
            .any(|&idx| self.config.disable_lists[idx].iter().any(|d| d == rule_id))
    }
}

impl Config {
    /// Defaults-only config — used by tests and as the base layer
    /// when no `comply.toml` is found in the project tree.
    pub fn default() -> Self {
        // defaults::build_default_config() is statically known to compile;
        // a panic here means a programmer bug in the defaults table, not a
        // runtime condition.
        Self::from_raw(defaults::build_default_config()) // comply-ignore: rust-no-unwrap — defaults are static.
            .expect("default config must compile")
    }

    /// Walk up from `start_dir` looking for the nearest `comply.toml`.
    /// A relative `start_dir` is resolved against the current working
    /// directory first, so the walk continues above the cwd: scanning a
    /// subdirectory still loads the repository's `comply.toml`.
    /// If one is found, layer the user's overrides on top of the
    /// defaults; otherwise return the defaults verbatim.
    pub fn load_from(start_dir: &Path) -> Result<Self> {
        let Some(path) = find_comply_toml(start_dir) else {
            return Ok(Self::default());
        };
        let user_text = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let user: ComplyToml = toml::from_str(&user_text)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        let merged = merge(defaults::build_default_config(), user);
        let mut config = Self::from_raw(merged)?;
        if let Some(dir) = path.parent() {
            // Both callers chdir before loading, never after.
            // Relative linted paths are spelled against this cwd.
            config.glob_space = GlobSpace::new(dir, std::env::current_dir().unwrap_or_default());
            config.dir = Some(dir.to_path_buf());
        }
        Ok(config)
    }

    /// Directory of the loaded `comply.toml`.
    /// It anchors config paths, `[overrides]` globs included.
    #[must_use]
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Return the embedded `defaults.toml` verbatim — used by
    /// `comply config init` to seed a project's `comply.toml`.
    /// Returning the raw file preserves comments, section ordering,
    /// and the commented-out examples (e.g. `id-length` exceptions)
    /// that a round-trip through `toml::to_string_pretty` would erase.
    #[must_use]
    pub fn print_default_toml() -> String {
        defaults::default_toml_text().to_string()
    }

    #[must_use]
    pub fn theme(&self) -> Option<&str> {
        self.raw.theme.as_deref()
    }

    /// User-configured additional graph roots (globs relative to project root).
    #[must_use]
    pub fn entrypoints(&self) -> &[String] {
        &self.raw.entrypoints
    }

    /// The `[clippy]` table, rendered as-is into the generated clippy.toml.
    #[must_use]
    pub fn clippy_passthrough(&self) -> &toml::Table {
        &self.raw.clippy
    }

    /// True if `rule_id` is enabled for `file_path`. Combines:
    ///   - global `[rules.<id>] disabled = true` (kills the rule everywhere)
    ///   - per-glob `[overrides."<g>"] disable = [<id>]` (kills it for matches)
    #[must_use]
    pub fn is_rule_enabled(&self, rule_id: &str, file_path: &Path) -> bool {
        self.rules_for(file_path).is_enabled(rule_id)
    }

    /// Matches the `[overrides]` globs against `file_path` once.
    /// Per-rule checks then cost no path work.
    #[must_use]
    pub fn rules_for(&self, file_path: &Path) -> PathRules<'_> {
        let matched = if self.glob_matcher.is_empty() {
            Vec::new()
        } else {
            // Globs are relative to the `comply.toml` directory.
            // Paths may be `./`-prefixed, cwd-relative or absolute.
            self.glob_matcher.matches(&*self.glob_space.relativize(file_path))
        };
        PathRules { config: self, matched }
    }

    /// True when the project has no per-glob `[overrides."..."]` blocks, so
    /// `is_rule_enabled` is path-independent: its result for a given rule is
    /// the same for every file. Lets the engine compute the per-rule enabled
    /// flags once per run instead of once per (rule × file).
    #[must_use]
    pub fn path_overrides_empty(&self) -> bool {
        self.glob_matcher.is_empty()
    }

    /// True if `rule_id` is disabled everywhere via `[rules.<id>] disabled =
    /// true`. Lets project-wide phases (e.g. clone detection) skip work whose
    /// every diagnostic would otherwise be computed and then filtered away.
    /// Ignores per-glob overrides, which only narrow a rule rather than kill it.
    #[must_use]
    pub fn is_rule_globally_disabled(&self, rule_id: &str) -> bool {
        self.raw
            .rules
            .get(rule_id)
            .is_some_and(|r| r.disabled == Some(true))
    }

    /// Iterate over every `[rules.<id>]` block the user (or the
    /// defaults) has configured. Returns `(rule_id, &RuleConfig)`
    /// pairs. Used by the clippy module to discover which lints to
    /// enable explicitly and which thresholds to write into the
    /// generated `clippy.toml`.
    pub fn iter_rules(&self) -> impl Iterator<Item = (&str, &RuleConfig)> {
        self.raw.rules.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Read a numeric threshold for `rule_id`. Panics if the key is
    /// missing from the merged config (defaults + user) — by design,
    /// `src/config/defaults.toml` is the single source of truth and
    /// any rule that asks for a knob must have declared it there.
    /// A fallback argument would silently diverge from the TOML the
    /// day one side gets updated and the other doesn't.
    #[must_use]
    pub fn threshold(&self, rule_id: &str, key: &str, lang: Language) -> usize {
        let value = self.extra_value(rule_id, key, lang);
        let Some(n) = value.as_integer().and_then(|n| usize::try_from(n).ok()) else {
            panic!(
                "config key `[rules.\"{rule_id}\"] {key}` must be a \
                 non-negative integer, got {value:?}"
            );
        };
        n
    }

    /// Read a float-valued threshold for `rule_id`. Used by rules whose
    /// knob is a fraction / probability (overlap ratios, confidence
    /// thresholds) rather than a count. Integer values in TOML are
    /// accepted and coerced (so `min_ratio = 1` behaves as `1.0`).
    /// Panics with a clear message when the key is absent — same
    /// contract as `threshold`: defaults.toml is authoritative.
    #[must_use]
    pub fn float(&self, rule_id: &str, key: &str, lang: Language) -> f64 {
        let value = self.extra_value(rule_id, key, lang);
        if let Some(f) = value.as_float() {
            return f;
        }
        if let Some(n) = value.as_integer() {
            return n as f64;
        }
        panic!("config key `[rules.\"{rule_id}\"] {key}` must be a number, got {value:?}");
    }

    /// Boolean config flag for `rule_id`. Panics if the key is absent from
    /// the merged config — add it to `src/config/defaults.toml` as the
    /// authoritative default.
    #[must_use]
    pub fn bool_flag(&self, rule_id: &str, key: &str, lang: Language) -> bool {
        let value = self.extra_value(rule_id, key, lang);
        let Some(b) = value.as_bool() else {
            panic!("config key `[rules.\"{rule_id}\"] {key}` must be a boolean, got {value:?}");
        };
        b
    }

    /// String-valued config option for `rule_id` (e.g. an enum-like
    /// `style = "block"`). Panics if the key is absent from the merged
    /// config — add it to `src/config/defaults.toml` as the authoritative
    /// default.
    #[must_use]
    pub fn string(&self, rule_id: &str, key: &str, lang: Language) -> &str {
        let value = self.extra_value(rule_id, key, lang);
        let Some(s) = value.as_str() else {
            panic!("config key `[rules.\"{rule_id}\"] {key}` must be a string, got {value:?}");
        };
        s
    }

    /// Shared lookup for the mandatory-key accessors.
    /// Panics with one uniform "missing key" message.
    fn extra_value(&self, rule_id: &str, key: &str, lang: Language) -> &toml::Value {
        if let Some(value) = self
            .lang_config
            .get(rule_id)
            .and_then(|by_lang| by_lang.get(&lang))
            .and_then(|extras| extras.get(key))
        {
            return value;
        }
        let Some(value) = self.raw.rules.get(rule_id).and_then(|r| r.extra.get(key)) else {
            panic!(
                "config key `[rules.\"{rule_id}\"] {key}` is missing — \
                 add it to `src/config/defaults.toml`"
            );
        };
        value
    }

    /// Read a list of strings from `[rules.<rule_id>] <key> = [...]`.
    /// Non-string entries and absent keys collapse to an empty vec, so
    /// the caller can treat "not configured" and "configured empty" the
    /// same way. Used by rules that match against a user-configured
    /// pattern list (e.g. `ts-no-restricted-imports`).
    #[must_use]
    pub fn string_list(&self, rule_id: &str, key: &str, lang: Language) -> Vec<String> {
        let value = self
            .lang_config
            .get(rule_id)
            .and_then(|by_lang| by_lang.get(&lang))
            .and_then(|extras| extras.get(key))
            .or_else(|| self.raw.rules.get(rule_id).and_then(|r| r.extra.get(key)));
        value
            .and_then(toml::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Read a list of strings a rule cannot run without — its vocabulary,
    /// not an opt-in extra. Panics when the key is absent or holds a
    /// non-string entry: `src/config/defaults.toml` is authoritative, so a
    /// missing vocabulary is a packaging bug, and silently returning an empty
    /// list would turn the rule off without telling anyone. An explicitly
    /// configured `[]` is honored — that one *is* a user choice.
    #[must_use]
    pub fn required_string_list(&self, rule_id: &str, key: &str, lang: Language) -> Vec<String> {
        let value = self.extra_value(rule_id, key, lang);
        let Some(entries) = value.as_array() else {
            panic!(
                "config key `[rules.\"{rule_id}\"] {key}` must be an array of strings, got {value:?}"
            );
        };
        entries
            .iter()
            .map(|entry| {
                let Some(text) = entry.as_str() else {
                    panic!(
                        "config key `[rules.\"{rule_id}\"] {key}` must hold strings, got {entry:?}"
                    );
                };
                text.to_string()
            })
            .collect()
    }

    /// Read `[[rules.<rule_id>.<key>]]` as tables, in declaration order.
    /// Panics unless the key holds an array of tables.
    #[must_use]
    pub fn table_list(&self, rule_id: &str, key: &str, lang: Language) -> Vec<&toml::Table> {
        let configured = self.extra_value(rule_id, key, lang);
        let Some(tables) = configured
            .as_array()
            .and_then(|entries| entries.iter().map(toml::Value::as_table).collect())
        else {
            panic!(
                "config key `[rules.\"{rule_id}\"] {key}` must be an array of tables, got {configured:?}"
            );
        };
        tables
    }

    /// Read `[rules.<rule_id>.<key>]` as a keyed table.
    /// Panics unless the key holds a table.
    #[must_use]
    pub fn table(&self, rule_id: &str, key: &str, lang: Language) -> &toml::Table {
        let configured = self.extra_value(rule_id, key, lang);
        let Some(table) = configured.as_table() else {
            panic!("config key `[rules.\"{rule_id}\"] {key}` must be a table, got {configured:?}");
        };
        table
    }

    fn from_raw(mut raw: ComplyToml) -> Result<Self> {
        let mut builder = GlobSetBuilder::new();
        let mut disable_lists: Vec<Vec<String>> = Vec::new();
        for (pattern, override_cfg) in &raw.overrides {
            // Normalize keys the same way as the paths they match against:
            // a leading `./` is dropped so both `./src/**` and `src/**`
            // resolve to the same glob.
            let normalized = pattern.strip_prefix("./").unwrap_or(pattern);
            let glob = Glob::new(normalized)
                .with_context(|| format!("invalid glob in [overrides.\"{pattern}\"]"))?;
            builder.add(glob);
            disable_lists.push(override_cfg.disable.clone());
        }
        let glob_matcher = builder
            .build()
            .context("failed to compile [overrides] globs")?;

        let lang_config = build_lang_config(&mut raw)?;

        Ok(Self {
            raw,
            glob_matcher,
            disable_lists,
            lang_config,
            dir: None,
            glob_space: GlobSpace::default(),
        })
    }
}

const ALL_LANGUAGES: [Language; 14] = [
    Language::TypeScript,
    Language::Tsx,
    Language::JavaScript,
    Language::Rust,
    Language::Vue,
    Language::Toml,
    Language::Json,
    Language::Css,
    Language::Yaml,
    Language::Dockerfile,
    Language::Sql,
    Language::Markdown,
    Language::Html,
    Language::Nginx,
];

/// Extract language-qualified rule keys (e.g. `"id-length.ts"`,
/// `"id-length.{ts,rs}"`, `"id-length.ts*"`) from `raw.rules` and
/// return them as a lookup table keyed by `(base_rule_id, Language)`.
/// Matched keys are removed from `raw.rules` so they don't pollute
/// `iter_rules()`.
fn build_lang_config(raw: &mut ComplyToml) -> Result<LangConfigMap> {
    let mut lang_config: LangConfigMap = FxHashMap::default();
    let mut qualified_keys: Vec<String> = Vec::new();

    for (key, rule_cfg) in raw.rules.iter() {
        let Some(dot_pos) = key.rfind('.') else {
            continue;
        };
        let base_id = &key[..dot_pos];
        let suffix = &key[dot_pos + 1..];
        let glob =
            Glob::new(suffix).with_context(|| format!("invalid lang glob in [rules.\"{key}\"]"))?;
        let matcher = glob.compile_matcher();
        let mut matched_any = false;
        for &lang in &ALL_LANGUAGES {
            if matcher.is_match(lang.config_suffix()) {
                lang_config
                    .entry(base_id.to_string())
                    .or_default()
                    .entry(lang)
                    .or_default()
                    .extend(rule_cfg.extra.iter().map(|(k, v)| (k.clone(), v.clone())));
                matched_any = true;
            }
        }
        if matched_any {
            qualified_keys.push(key.clone());
        }
    }

    for key in &qualified_keys {
        raw.rules.remove(key);
    }

    Ok(lang_config)
}

/// Walk up from `start` looking for `comply.toml`. Returns the absolute
/// path to the file if one is found, or `None` if we hit the filesystem
/// root without finding one. The path is made absolute lexically (no
/// symlink resolution), so the walk visits `start` and its parents the
/// way they are spelled, then every directory above the cwd.
fn find_comply_toml(start: &Path) -> Option<PathBuf> {
    // `Path::new("a.rs").parent()` is `""`, which `absolute` rejects.
    let start = if start.as_os_str().is_empty() {
        Path::new(".")
    } else {
        start
    };
    std::path::absolute(start)
        .ok()?
        .ancestors()
        .map(|dir| dir.join(CONFIG_FILE_NAME))
        .find(|candidate| candidate.is_file())
}

/// Layer `user` on top of `base`. Per-rule overrides merge field-by-field:
/// the user's `disabled`, `severity`, and individual `extra` knobs win,
/// while everything they didn't touch falls back to the default.
/// Per-path overrides replace whatever was at that glob.
fn merge(mut base: ComplyToml, user: ComplyToml) -> ComplyToml {
    if user.theme.is_some() {
        base.theme = user.theme;
    }
    if !user.entrypoints.is_empty() {
        base.entrypoints = user.entrypoints;
    }
    for (rule_id, user_rule) in user.rules {
        let entry = base.rules.entry(rule_id).or_default();
        if let Some(d) = user_rule.disabled {
            entry.disabled = Some(d);
        }
        if let Some(e) = user_rule.enabled {
            entry.enabled = Some(e);
        }
        for (k, v) in user_rule.extra {
            entry.extra.insert(k, v);
        }
    }
    for (glob, override_cfg) in user.overrides {
        base.overrides.insert(glob, override_cfg);
    }
    base.clippy.extend(user.clippy);
    base
}

// Workaround: serde serialization needs ComplyToml to be Serialize for
// `print_default_toml`. Wire it up here rather than in schema.rs so the
// public schema struct stays minimal.
mod serialize_impl {
    use super::schema::{ComplyToml, OverrideConfig, RuleConfig};
    use serde::ser::SerializeStruct;
    use serde::{Serialize, Serializer};

    impl Serialize for ComplyToml {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            let mut state = s.serialize_struct("ComplyToml", 3)?;
            state.serialize_field("entrypoints", &self.entrypoints)?;
            state.serialize_field("rules", &self.rules)?;
            state.serialize_field("overrides", &self.overrides)?;
            state.end()
        }
    }

    impl Serialize for RuleConfig {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            // Inline `extra` into the rule's table so it reads as
            // `[rules.foo] max = 30` instead of `[rules.foo.extra]`.
            use serde::ser::SerializeMap;
            let mut len = self.extra.len();
            if self.disabled.is_some() {
                len += 1;
            }
            let mut map = s.serialize_map(Some(len))?;
            if let Some(d) = self.disabled {
                map.serialize_entry("disabled", &d)?;
            }
            for (k, v) in &self.extra {
                map.serialize_entry(k, v)?;
            }
            map.end()
        }
    }

    impl Serialize for OverrideConfig {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            let mut state = s.serialize_struct("OverrideConfig", 1)?;
            state.serialize_field("disable", &self.disable)?;
            state.end()
        }
    }
}

#[cfg(test)]
impl Config {
    /// Build a default `Config` with the given entrypoints globs set.
    /// Used by `dead-export` and `unused-file` regression tests.
    pub fn with_entrypoints(globs: Vec<String>) -> Self {
        let mut cfg = Self::default();
        cfg.raw.entrypoints = globs;
        cfg
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    #[should_panic(expected = "[rules.\"no-clones\"] min_distinct_trigrams")]
    fn no_clones_panics_naming_missing_key() {
        let raw: ComplyToml = toml::from_str("[rules.no-clones]\nmin_tokens = 100\n").unwrap();
        let cfg = Config::from_raw(raw).unwrap();
        let _ = crate::cross_file_cache::lint_files::<crate::clone_detection::Pass>(
            &[],
            &[],
            &cfg,
            None,
        );
    }

    #[test]
    fn default_config_returns_known_thresholds() {
        let cfg = Config::default();
        assert_eq!(
            cfg.threshold("max-function-lines", "max", Language::TypeScript),
            30
        );
        assert_eq!(
            cfg.threshold("max-file-lines", "max", Language::TypeScript),
            200
        );
    }

    #[test]
    fn no_duplicate_type_definition_min_properties_default_is_four() {
        // Coincidental 3-field shapes collide too often; the floor sits above them.
        let cfg = Config::default();
        assert_eq!(
            cfg.threshold(
                "no-duplicate-type-definition",
                "min_properties",
                Language::TypeScript
            ),
            4
        );
    }

    #[test]
    fn type_safety_rules_are_opt_in() {
        let ids = [
            "no-chained-type-assertions",
            "no-widen-then-assert",
            "require-safety-comment-for-type-assertion",
            "no-unknown-parameters",
            "no-unsafe-dictionary-type",
            "no-runtime-typeof",
            "no-known-value-widening",
        ];
        let defaults = Config::default();
        assert!(ids.iter().all(|id| defaults.is_rule_globally_disabled(id)));
        let project_dir = TempDir::new().unwrap();
        let enabled: String = ids
            .iter()
            .map(|id| format!("[rules.{id}]\ndisabled = false\n"))
            .collect();
        fs::write(project_dir.path().join("comply.toml"), enabled).unwrap();
        let cfg = Config::load_from(project_dir.path()).unwrap();
        assert!(ids.iter().all(|id| !cfg.is_rule_globally_disabled(id)));
    }

    #[test]
    #[should_panic(expected = "is missing")]
    fn threshold_panics_when_key_missing() {
        let cfg = Config::default();
        let _ = cfg.threshold("does-not-exist", "max", Language::TypeScript);
    }

    #[test]
    fn string_list_returns_empty_when_unconfigured() {
        let cfg = Config::default();
        assert!(
            cfg.string_list("does-not-exist", "patterns", Language::TypeScript)
                .is_empty()
        );
    }

    #[test]
    fn string_list_reads_user_array() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("comply.toml");
        fs::write(
            &cfg_path,
            r#"
            [rules.ts-no-restricted-imports]
            patterns = ["@banned/*", "legacy"]
            "#,
        )
        .unwrap();
        let cfg = Config::load_from(tmp.path()).unwrap();
        let list = cfg.string_list("ts-no-restricted-imports", "patterns", Language::TypeScript);
        assert_eq!(list, vec!["@banned/*", "legacy"]);
    }

    #[test]
    fn table_list_reads_entries_in_order() {
        let project_dir = TempDir::new().unwrap();
        fs::write(
            project_dir.path().join("comply.toml"),
            r#"
            [[rules.x.entries]]
            message = "a"
            pattern = "p"

            [[rules.x.entries]]
            message = "b"
            "#,
        )
        .unwrap();
        let cfg = Config::load_from(project_dir.path()).unwrap();
        let entries = cfg.table_list("x", "entries", Language::TypeScript);
        let messages: Vec<_> = entries.iter().map(|e| e["message"].as_str()).collect();
        assert_eq!(messages, vec![Some("a"), Some("b")]);
        assert_eq!(entries[0]["pattern"].as_str(), Some("p"));
    }

    #[test]
    fn table_list_defaults_to_empty_list() {
        let base: ComplyToml = toml::from_str("[rules.x]\nentries = []").unwrap();
        let user: ComplyToml = toml::from_str("[rules.x]\ndisabled = false").unwrap();
        let cfg = Config::from_raw(merge(base, user)).unwrap();
        assert!(
            cfg.table_list("x", "entries", Language::TypeScript)
                .is_empty()
        );
    }

    #[test]
    #[should_panic(expected = "[rules.\"x\"] entries` must be an array of tables")]
    fn table_list_rejects_non_array() {
        let project_dir = TempDir::new().unwrap();
        fs::write(
            project_dir.path().join("comply.toml"),
            "[rules.x]\nentries = \"oops\"",
        )
        .unwrap();
        let cfg = Config::load_from(project_dir.path()).unwrap();
        let _ = cfg.table_list("x", "entries", Language::TypeScript);
    }

    #[test]
    fn table_reads_keyed_entries() {
        let project_dir = TempDir::new().unwrap();
        fs::write(
            project_dir.path().join("comply.toml"),
            "[rules.x.modules]\na = [\"b\"]\nc = []",
        )
        .unwrap();
        let cfg = Config::load_from(project_dir.path()).unwrap();
        let modules = cfg.table("x", "modules", Language::TypeScript);
        let keys: Vec<_> = modules.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["a", "c"]);
        assert_eq!(modules["a"], toml::Value::from(vec!["b"]));
    }

    #[test]
    #[should_panic(expected = "[rules.\"x\"] modules` must be a table")]
    fn table_rejects_non_table() {
        let project_dir = TempDir::new().unwrap();
        fs::write(
            project_dir.path().join("comply.toml"),
            "[rules.x]\nmodules = \"oops\"",
        )
        .unwrap();
        let cfg = Config::load_from(project_dir.path()).unwrap();
        let _ = cfg.table("x", "modules", Language::TypeScript);
    }

    #[test]
    fn user_config_overrides_threshold() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("comply.toml");
        fs::write(
            &cfg_path,
            r#"
            [rules.max-function-lines]
            max = 80
            "#,
        )
        .unwrap();
        let cfg = Config::load_from(tmp.path()).unwrap();
        assert_eq!(
            cfg.threshold("max-function-lines", "max", Language::TypeScript),
            80
        );
        // Other defaults still intact.
        assert_eq!(
            cfg.threshold("max-file-lines", "max", Language::TypeScript),
            200
        );
    }

    #[test]
    fn disabled_rule_is_filtered_globally() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("comply.toml");
        fs::write(
            &cfg_path,
            r#"
            [rules.max-function-lines]
            disabled = true
            "#,
        )
        .unwrap();
        let cfg = Config::load_from(tmp.path()).unwrap();
        assert!(!cfg.is_rule_enabled("max-function-lines", Path::new("src/foo.rs")));
        assert!(cfg.is_rule_enabled("max-file-lines", Path::new("src/foo.rs")));
    }

    #[test]
    fn glob_override_disables_rule_only_for_matching_paths() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("comply.toml");
        fs::write(
            &cfg_path,
            r#"
            [overrides."tests/**"]
            disable = ["rust-no-unwrap"]
            "#,
        )
        .unwrap();
        let cfg = Config::load_from(tmp.path()).unwrap();
        assert!(!cfg.is_rule_enabled("rust-no-unwrap", Path::new("tests/foo.rs")));
        assert!(cfg.is_rule_enabled("rust-no-unwrap", Path::new("src/foo.rs")));
    }

    #[test]
    fn override_matches_regardless_of_dot_slash_prefix() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("comply.toml");
        fs::write(
            &cfg_path,
            r#"
            [overrides."src/api/errors/from-database.ts"]
            disable = ["intermediate-variables"]

            [overrides."src/api/test-helpers/**"]
            disable = ["rust-no-unwrap"]
            "#,
        )
        .unwrap();
        let cfg = Config::load_from(tmp.path()).unwrap();
        // Engine reports paths with a `./` prefix; the unprefixed override
        // key must still match (the issue's reproducer).
        assert!(!cfg.is_rule_enabled(
            "intermediate-variables",
            Path::new("./src/api/errors/from-database.ts")
        ));
        assert!(!cfg.is_rule_enabled(
            "rust-no-unwrap",
            Path::new("./src/api/test-helpers/setup-env.ts")
        ));
        // The previously-working prefixed form keeps matching too.
        assert!(!cfg.is_rule_enabled(
            "intermediate-variables",
            Path::new("src/api/errors/from-database.ts")
        ));
    }

    #[test]
    fn dot_slash_prefixed_override_key_still_matches() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("comply.toml");
        fs::write(
            &cfg_path,
            r#"
            [overrides."./src/api/errors/from-database.ts"]
            disable = ["intermediate-variables"]
            "#,
        )
        .unwrap();
        let cfg = Config::load_from(tmp.path()).unwrap();
        assert!(!cfg.is_rule_enabled(
            "intermediate-variables",
            Path::new("./src/api/errors/from-database.ts")
        ));
        assert!(!cfg.is_rule_enabled(
            "intermediate-variables",
            Path::new("src/api/errors/from-database.ts")
        ));
    }

    /// Loads `dir/comply.toml` disabling `no-debugger` under `src/gen/**`.
    /// The load sees `cwd` as the working directory.
    fn gen_override_config(dir: &Path, cwd: &Path) -> Config {
        fs::write(
            dir.join("comply.toml"),
            r#"
            [overrides."src/gen/**"]
            disable = ["no-debugger"]
            "#,
        )
        .unwrap();
        let mut cfg = Config::load_from(dir).unwrap();
        cfg.glob_space = GlobSpace::new(dir, cwd.to_path_buf());
        cfg
    }

    // Regression for #496: unused-file emits canonical absolute paths.
    // They must match globs relative to `comply.toml`.
    #[test]
    fn absolute_path_under_the_config_dir_matches_relative_glob() {
        let project = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let cfg = gen_override_config(project.path(), elsewhere.path());
        assert!(!cfg.is_rule_enabled("no-debugger", &project.path().join("src/gen/body.ts")));
        assert!(cfg.is_rule_enabled("no-debugger", &project.path().join("src/app/body.ts")));
    }

    #[test]
    fn canonical_spelling_of_the_config_dir_matches() {
        let project = TempDir::new().unwrap();
        let real = project.path().join("real");
        let link = project.path().join("link");
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let cfg = gen_override_config(&link, project.path());
        let canonical = real.canonicalize().unwrap();
        assert!(!cfg.is_rule_enabled("no-debugger", &link.join("src/gen/x.ts")));
        assert!(!cfg.is_rule_enabled("no-debugger", &canonical.join("src/gen/x.ts")));
        assert!(cfg.is_rule_enabled("no-debugger", &canonical.join("src/app/x.ts")));
    }

    #[test]
    fn relative_path_from_a_subdirectory_cwd_matches() {
        let project = TempDir::new().unwrap();
        let cfg = gen_override_config(project.path(), &project.path().join("src"));
        assert!(!cfg.is_rule_enabled("no-debugger", Path::new("./gen/b.ts")));
        assert!(!cfg.is_rule_enabled("no-debugger", Path::new("gen/b.ts")));
        assert!(cfg.is_rule_enabled("no-debugger", Path::new("app/b.ts")));
    }

    #[test]
    fn relative_path_when_cwd_is_above_the_config_dir_matches() {
        let project = TempDir::new().unwrap();
        let proj = project.path().join("proj");
        fs::create_dir(&proj).unwrap();
        let cfg = gen_override_config(&proj, project.path());
        assert!(!cfg.is_rule_enabled("no-debugger", Path::new("proj/src/gen/b.ts")));
        assert!(cfg.is_rule_enabled("no-debugger", Path::new("proj/src/app/b.ts")));
    }

    #[test]
    fn path_outside_the_config_dir_is_matched_as_spelled() {
        let project = TempDir::new().unwrap();
        fs::write(
            project.path().join("comply.toml"),
            r#"
            [overrides."src/**"]
            disable = ["no-debugger"]

            [overrides."**/a.ts"]
            disable = ["no-console"]
            "#,
        )
        .unwrap();
        let mut cfg = Config::load_from(project.path()).unwrap();
        cfg.glob_space = GlobSpace::new(project.path(), project.path().to_path_buf());
        let outside = Path::new("/elsewhere/a.ts");
        assert!(cfg.is_rule_enabled("no-debugger", outside));
        assert!(!cfg.is_rule_enabled("no-console", outside));
    }

    /// `rules_for` answers like `is_rule_enabled`.
    /// This holds for every spelling of the path.
    #[test]
    fn rules_for_agrees_with_is_rule_enabled() {
        let project = TempDir::new().unwrap();
        let real = project.path().join("real");
        let link = project.path().join("link");
        fs::create_dir_all(real.join("src")).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        fs::write(
            link.join("comply.toml"),
            r#"
            [rules.no-alert]
            disabled = true

            [overrides."src/gen/**"]
            disable = ["no-debugger"]

            [overrides."**/a.ts"]
            disable = ["no-console"]
            "#,
        )
        .unwrap();
        let mut cfg = Config::load_from(&link).unwrap();
        cfg.glob_space = GlobSpace::new(&link, link.clone());
        let canonical = real.canonicalize().unwrap();
        let mut from_src = Config::load_from(&link).unwrap();
        from_src.glob_space = GlobSpace::new(&link, link.join("src"));

        // (config, path, no-alert, no-debugger, no-console, no-eval)
        let cases: [(&Config, PathBuf, [bool; 4]); 8] = [
            (&cfg, PathBuf::from("./src/gen/x.ts"), [false, false, true, true]),
            (&cfg, PathBuf::from("src/gen/x.ts"), [false, false, true, true]),
            (&cfg, link.join("src/gen/x.ts"), [false, false, true, true]),
            (&cfg, canonical.join("src/gen/a.ts"), [false, false, false, true]),
            (&cfg, link.join("src/app/x.ts"), [false, true, true, true]),
            (&cfg, PathBuf::from("/elsewhere/src/gen/a.ts"), [false, true, false, true]),
            (&from_src, PathBuf::from("./gen/x.ts"), [false, false, true, true]),
            (&from_src, PathBuf::from("app/a.ts"), [false, true, false, true]),
        ];
        let ids = ["no-alert", "no-debugger", "no-console", "no-eval"];
        for (config, path, expected) in &cases {
            let rules = config.rules_for(path);
            for (id, &want) in ids.iter().zip(expected) {
                assert_eq!(rules.is_enabled(id), want, "{id} on {}", path.display());
                assert_eq!(config.is_rule_enabled(id, path), want, "{id} on {}", path.display());
            }
        }
    }

    #[test]
    fn rules_for_without_overrides_follows_only_the_global_flag() {
        let project = TempDir::new().unwrap();
        fs::write(
            project.path().join("comply.toml"),
            "[rules.no-alert]\ndisabled = true\n",
        )
        .unwrap();
        let cfg = Config::load_from(project.path()).unwrap();
        assert!(cfg.path_overrides_empty());
        let rules = cfg.rules_for(Path::new("src/gen/x.ts"));
        assert!(!rules.is_enabled("no-alert"));
        assert!(rules.is_enabled("no-debugger"));
    }

    #[test]
    fn missing_config_falls_back_to_defaults() {
        let tmp = TempDir::new().unwrap();
        // No comply.toml in tmp or any ancestor (we may walk up to a
        // real one, that's fine — what we test is "no panic").
        let cfg = Config::load_from(tmp.path()).unwrap();
        // The default for max-function-lines is 30, regardless of
        // whether we walked into a real workspace.
        let _ = cfg.threshold("max-function-lines", "max", Language::TypeScript);
    }

    #[test]
    fn print_default_toml_renders_expected_section() {
        let text = Config::print_default_toml();
        // toml::to_string_pretty inlines empty parents and emits the
        // dotted form, so we expect `[rules.max-function-lines]`.
        assert!(text.contains("[rules.max-function-lines]"));
        assert!(text.contains("max ="));
    }

    #[test]
    fn lang_qualified_key_overrides_base() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("comply.toml"),
            r#"
            [rules."max-function-lines.ts"]
            max = 50
            "#,
        )
        .unwrap();
        let cfg = Config::load_from(tmp.path()).unwrap();
        assert_eq!(
            cfg.threshold("max-function-lines", "max", Language::TypeScript),
            50
        );
        assert_eq!(
            cfg.threshold("max-function-lines", "max", Language::Rust),
            30
        );
    }

    #[test]
    fn lang_brace_expansion_matches_multiple() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("comply.toml"),
            r#"
            [rules."max-function-lines.{ts,rs}"]
            max = 60
            "#,
        )
        .unwrap();
        let cfg = Config::load_from(tmp.path()).unwrap();
        assert_eq!(
            cfg.threshold("max-function-lines", "max", Language::TypeScript),
            60
        );
        assert_eq!(
            cfg.threshold("max-function-lines", "max", Language::Rust),
            60
        );
        assert_eq!(
            cfg.threshold("max-function-lines", "max", Language::Sql),
            30
        );
    }

    #[test]
    fn lang_glob_star_matches_prefix() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("comply.toml"),
            r#"
            [rules."max-function-lines.ts*"]
            max = 40
            "#,
        )
        .unwrap();
        let cfg = Config::load_from(tmp.path()).unwrap();
        assert_eq!(
            cfg.threshold("max-function-lines", "max", Language::TypeScript),
            40
        );
        assert_eq!(
            cfg.threshold("max-function-lines", "max", Language::Tsx),
            40
        );
        assert_eq!(
            cfg.threshold("max-function-lines", "max", Language::Rust),
            30
        );
    }

    #[test]
    fn lang_qualified_key_falls_through_for_missing_keys() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("comply.toml"),
            r#"
            [rules."id-length.rs"]
            min = 3
            "#,
        )
        .unwrap();
        let cfg = Config::load_from(tmp.path()).unwrap();
        assert_eq!(cfg.threshold("id-length", "min", Language::Rust), 3);
        let exceptions = cfg.string_list("id-length", "exceptions", Language::Rust);
        assert_eq!(exceptions, vec!["_", "t", "T"]);
    }

    #[test]
    fn lang_qualified_key_removed_from_iter_rules() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("comply.toml"),
            r#"
            [rules."max-function-lines.ts"]
            max = 50
            "#,
        )
        .unwrap();
        let cfg = Config::load_from(tmp.path()).unwrap();
        assert!(
            cfg.iter_rules()
                .all(|(id, _)| id == "max-function-lines" || !id.contains(".ts"))
        );
    }

    #[test]
    fn empty_start_resolves_against_the_cwd_to_an_absolute_path() {
        // `cargo test` runs in the crate root, which holds comply's own
        // `comply.toml`; `""` is what `Path::new("a.rs").parent()` yields.
        let found = find_comply_toml(Path::new("")).expect("crate root has a comply.toml");
        assert!(found.is_absolute(), "{}", found.display());
        assert_eq!(found, std::env::current_dir().unwrap().join(CONFIG_FILE_NAME));
    }
}
