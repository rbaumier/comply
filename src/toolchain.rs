//! Mandatory external toolchains.
//!
//! comply delegates part of its rule set to programs it does not own: clippy,
//! cargo-shear, oxlint, and the typescript-go checker behind the
//! type-aware sidecar. None is optional. Skipping one would silently
//! under-report, so comply refuses to run rather than print a false "clean".
//!
//! A refusal is a diagnosis, not a crash. This type is what every refusal
//! raises, so `main` can answer with the remedy instead of a bug-report banner.

use std::path::Path;

/// A toolchain comply requires but cannot use.
#[derive(Debug, thiserror::Error)]
pub enum ToolchainError {
    /// Absent, and one command installs it.
    #[error("{what}.\nInstall it with: {install_cmd}")]
    Missing { what: String, install_cmd: String },

    /// A gap comply can name but no single command closes.
    /// An interpreter with no one-line install, a checker API that won't start.
    #[error("{what}.")]
    Unusable { what: String },

    /// Installed, but older than comply's minimum version.
    #[error(
        "{tool} {found} at {} is too old (need >= {required}). Install: {install_cmd}",
        path.display()
    )]
    Outdated {
        tool: &'static str,
        found: String,
        path: std::path::PathBuf,
        required: &'static str,
        install_cmd: &'static str,
    },
}

/// `VersionReq` and `Comparator` refuse every prerelease.
/// The floor is therefore a plain `Version`, compared by precedence.
pub(crate) fn require_at_least(
    tool: &'static str,
    found: &str,
    path: &Path,
    required: &'static str,
    install_cmd: &'static str,
) -> Result<(), ToolchainError> {
    let found_version = semver::Version::parse(found).map_err(|_| ToolchainError::Unusable {
        what: format!(
            "{tool} at {} reports version `{found}`, which is not a semantic version",
            path.display()
        ),
    })?;
    let floor = semver::Comparator::parse(&format!(">={required}")).map_err(|_| {
        ToolchainError::Unusable {
            what: format!("comply's {tool} floor `{required}` is not a version"),
        }
    })?;
    let floor = semver::Version {
        major: floor.major,
        minor: floor.minor.unwrap_or(0),
        patch: floor.patch.unwrap_or(0),
        pre: floor.pre,
        build: semver::BuildMetadata::EMPTY,
    };
    if found_version >= floor {
        return Ok(());
    }
    Err(ToolchainError::Outdated {
        tool,
        found: found.to_owned(),
        path: path.to_path_buf(),
        required,
        install_cmd,
    })
}

/// `GOGC` for the Go type checkers: tsgolint and typescript-go.
/// Their heap is almost all live.
/// `GOGC=100` re-marks it on every doubling.
/// 400 cuts their CPU by a quarter, for +18 % peak RSS.
const TYPE_CHECKER_GOGC: &str = "400";

/// Sets that GC target for the checker `cmd` starts.
/// oxlint and node pass it to their Go child.
/// A user `GOGC` or `GOMEMLIMIT` wins: that is the opt-out.
pub fn tune_go_type_checker(cmd: &mut std::process::Command) {
    if let Some((key, value)) = go_gc_override(|key| std::env::var_os(key)) {
        cmd.env(key, value);
    }
}

/// The env var `tune_go_type_checker` sets, given comply's environment.
fn go_gc_override(
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<(&'static str, &'static str)> {
    let is_user_tuned = lookup("GOGC").is_some() || lookup("GOMEMLIMIT").is_some();
    (!is_user_tuned).then_some(("GOGC", TYPE_CHECKER_GOGC))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(keys: &[&str]) -> impl Fn(&str) -> Option<std::ffi::OsString> {
        let set_keys: Vec<String> = keys.iter().map(|&v| v.to_owned()).collect();
        move |key| set_keys.iter().any(|v| v == key).then(|| "1".into())
    }

    #[test]
    fn go_checkers_get_gogc_400_when_the_user_set_no_gc_knob() {
        assert_eq!(go_gc_override(env_with(&[])), Some(("GOGC", "400")));
    }

    #[test]
    fn a_user_gogc_or_gomemlimit_is_left_alone() {
        assert_eq!(go_gc_override(env_with(&["GOGC"])), None);
        assert_eq!(go_gc_override(env_with(&["GOMEMLIMIT"])), None);
    }

    #[test]
    fn missing_renders_the_install_command_on_its_own_line() {
        let err = ToolchainError::Missing {
            what: "oxlint is required but was not found".to_owned(),
            install_cmd: "npm install -g oxlint".to_owned(),
        };
        assert_eq!(
            err.to_string(),
            "oxlint is required but was not found.\nInstall it with: npm install -g oxlint"
        );
    }

    #[test]
    fn unusable_renders_a_single_sentence() {
        let err = ToolchainError::Unusable {
            what: "`node` was not found".to_owned(),
        };
        assert_eq!(err.to_string(), "`node` was not found.");
    }

    #[test]
    fn outdated_renders_tool_version_path_floor_and_install() {
        let err = ToolchainError::Outdated {
            tool: "oxlint",
            found: "1.80.0".to_owned(),
            path: "/usr/local/bin/oxlint".into(),
            required: "1.92",
            install_cmd: "npm install -g oxlint",
        };
        assert_eq!(
            err.to_string(),
            "oxlint 1.80.0 at /usr/local/bin/oxlint is too old (need >= 1.92). \
             Install: npm install -g oxlint"
        );
    }
}
