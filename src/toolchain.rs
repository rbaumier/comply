//! Mandatory external toolchains.
//!
//! comply delegates part of its rule set to programs it does not own: clippy,
//! cargo-shear, oxlint, and the typescript-go checker behind the
//! type-aware sidecar. None is optional. Skipping one would silently
//! under-report, so comply refuses to run rather than print a false "clean".
//!
//! A refusal is a diagnosis, not a crash. This type is what every refusal
//! raises, so `main` can answer with the remedy instead of a bug-report banner.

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

#[cfg(test)]
mod tests {
    use super::*;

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
