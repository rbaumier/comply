//! Wire-format DTOs for `cargo --message-format=json` output.
//!
//! Cargo emits one JSON object per line (JSONL stream): one for each
//! `compiler-message` (the diagnostic we want), one for each
//! `compiler-artifact`, one for `build-finished`, etc. We only care
//! about `reason == "compiler-message"`.
//!
//! Inside a compiler-message, the `message` field is rustc's diagnostic
//! format (also used by `rustc --error-format=json`).
//! The mirrors declare only the fields comply reads.
//! Serde ignores every other key by default.
//! They are `#[non_exhaustive]` because cargo's format gains fields.

use serde::Deserialize;

/// External wire format mirror — see comply:rust-serde-deny-unknown-fields.
/// Top-level cargo message envelope. We only deserialize the `reason`
/// discriminator and the `message` payload — every other field of the
/// envelope (target, package_id, manifest_path, etc.) is ignored.
#[derive(Debug, Deserialize)]
#[non_exhaustive]
pub struct CargoMessage {
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub message: Option<RustcDiagnostic>,
}

/// External wire format mirror — see comply:rust-serde-deny-unknown-fields.
/// A rustc/clippy diagnostic. Mirrors what `rustc --error-format=json`
/// produces inside a cargo `compiler-message`.
#[derive(Debug, Deserialize)]
#[non_exhaustive]
pub struct RustcDiagnostic {
    #[serde(default)]
    pub message: String,
    /// `code.code` is the lint name, e.g. `clippy::unwrap_used`.
    /// rustc messages without a code (build errors, parse errors)
    /// have `code: null`.
    #[serde(default)]
    pub code: Option<RustcCode>,
    #[serde(default)]
    pub spans: Vec<RustcSpan>,
    /// `note`, `help`, `warning`… on the sub-diagnostics in `children`.
    #[serde(default)]
    pub level: String,
    /// A `disallowed-*` entry's `reason` arrives as a `note` child.
    #[serde(default)]
    pub children: Vec<RustcDiagnostic>,
}

/// External wire format mirror — see comply:rust-serde-deny-unknown-fields.
#[derive(Debug, Deserialize)]
#[non_exhaustive]
pub struct RustcCode {
    #[serde(default)]
    pub code: String,
}

/// External wire format mirror — see comply:rust-serde-deny-unknown-fields.
#[derive(Debug, Deserialize)]
#[non_exhaustive]
pub struct RustcSpan {
    #[serde(default)]
    pub file_name: String,
    #[serde(default)]
    pub line_start: usize,
    #[serde(default)]
    pub column_start: usize,
    #[serde(default)]
    pub is_primary: bool,
}
