//! The node that runs comply's tools, found outside `PATH`.
//! Neither the caller's `PATH` nor the judged project picks it.

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use crate::output::path_line;
use crate::toolchain::ToolchainError;

/// Names the node in tests; debug builds only.
#[cfg(debug_assertions)]
const TEST_NODE: &str = "COMPLY_TEST_NODE";

/// Where system installs put node, tried after Volta's.
const SYSTEM_NODES: [&str; 3] = [
    "/opt/homebrew/bin/node",
    "/usr/local/bin/node",
    "/usr/bin/node",
];

/// The largest Volta platform file comply reads.
const PLATFORM_BYTES: u64 = 64 * 1024;

/// The node that runs the tools.
/// One under any of `roots` is refused.
pub(super) fn resolve(roots: &[PathBuf]) -> Result<PathBuf, ToolchainError> {
    static FOUND: OnceLock<Result<PathBuf, ToolchainError>> = OnceLock::new();
    let node = FOUND.get_or_init(find).clone()?;
    refuse_under(&node, roots)?;
    Ok(node)
}

/// The first node of `candidates` on disk.
fn find() -> Result<PathBuf, ToolchainError> {
    let candidates = candidates();
    if let Some(node) = candidates.iter().find(|node| node.is_file()) {
        return Ok(node.clone());
    }
    let tried: Vec<String> = candidates.iter().map(|node| path_line(node)).collect();
    Err(ToolchainError::Missing {
        what: format!(
            "comply runs oxlint and its type-aware checker with node, and found none at {}.\nIt never \
             takes node from PATH, which the caller or the project sets",
            tried.join(", ")
        ),
        install_cmd: "volta install node".to_owned(),
    })
}

/// Where comply looks for node, in order.
fn candidates() -> Vec<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(node) = std::env::var_os(TEST_NODE) {
        return vec![PathBuf::from(node)];
    }
    let volta = crate::toolchain::account_home().and_then(|home| volta_node(&home.join(".volta")));
    volta
        .into_iter()
        .chain(SYSTEM_NODES.iter().map(PathBuf::from))
        .collect()
}

/// The node Volta runs outside any project.
/// Its shim would follow the judged project's pin.
fn volta_node(volta: &Path) -> Option<PathBuf> {
    let mut raw = String::new();
    std::fs::File::open(volta.join("tools/user/platform.json"))
        .ok()?
        .take(PLATFORM_BYTES)
        .read_to_string(&mut raw)
        .ok()?;
    let platform: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let version = platform.pointer("/node/runtime")?.as_str()?;
    let mut parts = Path::new(version).components();
    let is_plain = matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    );
    is_plain.then(|| {
        volta
            .join("tools/image/node")
            .join(version)
            .join("bin/node")
    })
}

/// Refuses a `node` inside a project root, or leading there.
/// The judged project would pick the program comply runs.
fn refuse_under(node: &Path, roots: &[PathBuf]) -> Result<(), ToolchainError> {
    let real = node
        .canonicalize()
        .map_err(|err| ToolchainError::Unusable {
            what: format!("comply could not resolve {}: {err}", path_line(node)),
        })?;
    for root in roots {
        let real_root = root.canonicalize().unwrap_or_else(|_| root.clone());
        let is_inside = [node, real.as_path()]
            .iter()
            .any(|path| path.starts_with(root) || path.starts_with(&real_root));
        if is_inside {
            return Err(ToolchainError::Unusable {
                what: format!(
                    "{} leads to {}, inside {}, the project comply checks.\n\
                     comply never runs a node the project holds",
                    path_line(node),
                    path_line(&real),
                    path_line(root)
                ),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_inside_a_root_is_refused() {
        let root = tempfile::TempDir::new().unwrap();
        let node = root.path().join("node_modules/.bin/node");
        std::fs::create_dir_all(node.parent().unwrap()).unwrap();
        std::fs::write(&node, "").unwrap();
        let why = refuse_under(&node, &[root.path().to_path_buf()]).unwrap_err();
        assert!(
            why.to_string()
                .contains("never runs a node the project holds")
        );
    }

    #[test]
    fn a_node_outside_every_root_passes() {
        let root = tempfile::TempDir::new().unwrap();
        let elsewhere = tempfile::TempDir::new().unwrap();
        let node = elsewhere.path().join("node");
        std::fs::write(&node, "").unwrap();
        assert!(refuse_under(&node, &[root.path().to_path_buf()]).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_leading_into_a_root_is_refused() {
        let root = tempfile::TempDir::new().unwrap();
        let elsewhere = tempfile::TempDir::new().unwrap();
        let planted = root.path().join("node");
        std::fs::write(&planted, "").unwrap();
        let link = elsewhere.path().join("node");
        std::os::unix::fs::symlink(&planted, &link).unwrap();
        assert!(refuse_under(&link, &[root.path().to_path_buf()]).is_err());
    }

    #[test]
    fn volta_names_its_default_node_by_version() {
        let volta = tempfile::TempDir::new().unwrap();
        let user = volta.path().join("tools/user");
        std::fs::create_dir_all(&user).unwrap();
        let write = |runtime: &str| {
            let json = format!("{{\"node\": {{\"runtime\": \"{runtime}\", \"npm\": null}}}}");
            std::fs::write(user.join("platform.json"), json).unwrap();
        };
        write("25.9.0");
        let expected = volta.path().join("tools/image/node/25.9.0/bin/node");
        assert_eq!(volta_node(volta.path()), Some(expected));
        write("../../escape");
        assert_eq!(volta_node(volta.path()), None);
    }
}
