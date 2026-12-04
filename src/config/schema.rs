//! TOML schema for `comply.toml`.
//!
//! Two-section structure:
//!
//! - `[rules.<rule-id>]` — per-rule overrides applied to every file
//!     - `disabled = true` — skip the rule entirely
//!     - `<threshold-key> = <value>` — rule-specific knobs (max, min, etc.)
//!
//! - `[overrides."<glob>"]` — per-path overrides matched against the
//!   diagnostic's file path. Repeat for as many globs as needed.
//!     - `disable = ["rule-id-1", "rule-id-2"]` — silence these rules
//!       when the file matches the glob
//!     - Threshold overrides per rule are not supported in v2.6 — they
//!       collapse to global defaults inside the rule's check, since the
//!       check runs once per file before we know its glob bucket.
//!
//! Defaults are kept in `super::defaults` and merged into the user's
//! config at load time, so a user file with `[rules.max-function-lines]
//! max = 60` only changes that one knob, not the rest.

use rustc_hash::FxHashMap;
use serde::Deserialize;

/// Top-level shape of a `comply.toml` file. Both sections are optional;
/// an empty file is equivalent to "use every default".
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComplyToml {
    #[serde(default)]
    pub theme: Option<String>,
    /// Additional graph roots for `dead-export` / `unused-file`. Each entry is
    /// a glob (relative to CWD / project root) matching server entry files,
    /// CLI mains, workers, etc. Empty by default — frontend-only behavior
    /// unchanged.
    #[serde(default)]
    pub entrypoints: Vec<String>,
    /// Directories a tool writes, such as `.nuxt`.
    /// Their untracked configs may add to the tracked policy.
    /// Paths are relative to this file.
    #[serde(default)]
    pub generated: Vec<String>,
    #[serde(default)]
    pub rules: FxHashMap<String, RuleConfig>,
    #[serde(default)]
    pub overrides: FxHashMap<String, OverrideConfig>,
    /// Any `clippy.toml` key, copied verbatim into the generated file.
    /// `Some` as soon as the table is written, even empty.
    /// comply.toml is then the single source of clippy's config.
    #[serde(default)]
    pub clippy: Option<toml::Table>,
}

/// Per-rule overrides. Every field is optional — only the ones the
/// user actually sets get written to TOML, and merging respects that.
///
/// `extra` captures any rule-specific threshold (`max`, `min`,
/// `min_arms`, `min_ops`, `min_line_length`, `threshold`, `values`,
/// etc.) so each rule can pull its own knob without us hardcoding
/// the schema for every rule.
///
/// `enabled` only matters for clippy lints that default to `allow`:
/// `enabled = true` flips one on by adding a `-W` flag to the clippy
/// invocation. Tree-sitter rules ignore the field — they run as long
/// as `disabled` isn't `true`.
///
/// `deny_unknown_fields` is intentionally OMITTED: `extra` uses
/// `#[serde(flatten)]` to capture rule-specific threshold knobs
/// without hardcoding each one. `deny_unknown_fields` would reject
/// those threshold keys *before* the flatten could catch them.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct RuleConfig {
    #[serde(default)]
    pub disabled: Option<bool>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default, flatten)]
    pub extra: FxHashMap<String, toml::Value>,
}

/// Per-glob block. Use `disable = [...]` to silence specific rules
/// when the diagnostic's file path matches the glob key. The glob
/// syntax is the standard `globset` flavor: `**/*.rs`, `tests/**`,
/// `migrations/*.sql`, etc.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverrideConfig {
    #[serde(default)]
    pub disable: Vec<String>,
}
