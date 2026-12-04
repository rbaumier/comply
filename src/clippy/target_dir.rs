//! Where comply's cargo builds when mbx manages `target`.
//! mbx restores cached units into that link.
//! comply builds in `target/comply`, which mbx never fills.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::output::path_line;
use crate::toolchain::ToolchainError;

/// comply's own directory under a linked `target`.
const OWN_DIR: &str = "comply";

/// Builds `cmd` in `target/comply` when `workspace/target` is a link.
/// The caller's `CARGO_TARGET_DIR` wins.
/// A missing link target is recreated only in mbx's store.
pub(crate) fn apply(cmd: &mut Command, workspace: &Path) -> Result<(), ToolchainError> {
    let is_chosen = std::env::var_os("CARGO_TARGET_DIR").is_some_and(|dir| !dir.is_empty());
    let link = workspace.join("target");
    let is_link = std::fs::symlink_metadata(&link).is_ok_and(|meta| meta.file_type().is_symlink());
    if is_chosen || !is_link {
        return Ok(());
    }
    match std::fs::metadata(&link) {
        Ok(meta) if meta.is_dir() => {}
        Err(err) if err.kind() == ErrorKind::NotFound => repair(&link)?,
        Ok(_) => return Err(refused(&link, "is not a directory")),
        Err(err) => return Err(refused(&link, &format!("cannot be read: {err}"))),
    }
    cmd.env("CARGO_TARGET_DIR", link.join(OWN_DIR));
    Ok(())
}

/// Recreates the missing directory `link` leads to.
/// `mbx gc` removes it and leaves the link.
fn repair(link: &Path) -> Result<(), ToolchainError> {
    let dest =
        std::fs::read_link(link).map_err(|err| refused(link, &format!("cannot be read: {err}")))?;
    let dest = link
        .parent()
        .map_or_else(|| dest.clone(), |dir| dir.join(&dest));
    let store = account_store();
    let Some(dir) = store
        .as_deref()
        .and_then(|store| inside_store(&dest, store))
    else {
        let store = store.map_or_else(
            || "the account's mbx store, but it has no home".to_owned(),
            |store| format!("{}, this account's mbx store", path_line(&store)),
        );
        return Err(refused(
            link,
            &format!("is missing.\ncomply recreates it only inside {store}"),
        ));
    };
    std::fs::create_dir_all(&dir).map_err(|err| {
        refused(
            link,
            &format!("is missing, and comply could not create it: {err}"),
        )
    })
}

/// Refuses the link at `link`, naming where it leads.
fn refused(link: &Path, why: &str) -> ToolchainError {
    let dest = std::fs::read_link(link).map_or_else(
        |err| format!("a target it cannot read ({err})"),
        |dest| path_line(&dest),
    );
    ToolchainError::Unusable {
        what: format!(
            "{} links to {dest}, which {why}.\nNo Rust file was linted",
            path_line(link)
        ),
    }
}

/// `dest`, made canonical, when it lies strictly inside `store`.
fn inside_store(dest: &Path, store: &Path) -> Option<PathBuf> {
    let dest = canonical_prefix(dest)?;
    let store = canonical_prefix(store)?;
    (dest != store && dest.starts_with(&store)).then_some(dest)
}

/// `path` with its deepest existing ancestor made canonical.
/// The missing rest may hold only plain names.
fn canonical_prefix(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        if let Ok(found) = current.canonicalize() {
            return Some(
                missing
                    .into_iter()
                    .rev()
                    .fold(found, |dir, name| dir.join(name)),
            );
        }
        let Some(Component::Normal(name)) = current.components().next_back() else {
            return None;
        };
        missing.push(name);
        current = current.parent()?;
    }
}

/// Where mbx keeps this account's target views by default.
/// The home comes from the user database, never `$HOME`.
fn account_store() -> Option<PathBuf> {
    let caches = if cfg!(target_os = "macos") {
        "Library/Caches"
    } else {
        ".cache"
    };
    let home = crate::toolchain::account_home()?;
    Some(home.join(caches).join("mbx").join("targets"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn a_missing_view_inside_the_store_is_accepted() {
        let dir = TempDir::new().unwrap();
        let store = dir.path().join("store");
        std::fs::create_dir_all(store.join("v1")).unwrap();
        let view = store.join("v1/abc");
        let canonical = store.canonicalize().unwrap().join("v1/abc");
        assert_eq!(inside_store(&view, &store), Some(canonical));
    }

    #[test]
    fn the_store_itself_is_not_a_view() {
        let dir = TempDir::new().unwrap();
        let store = dir.path().join("store");
        std::fs::create_dir_all(&store).unwrap();
        assert_eq!(inside_store(&store, &store), None);
    }

    #[test]
    fn a_path_outside_the_store_is_refused() {
        let dir = TempDir::new().unwrap();
        let store = dir.path().join("store");
        std::fs::create_dir_all(&store).unwrap();
        let outside = dir.path().join("elsewhere/v1/abc");
        assert_eq!(inside_store(&outside, &store), None);
    }

    #[test]
    fn a_missing_parent_step_out_of_the_store_is_refused() {
        let dir = TempDir::new().unwrap();
        let store = dir.path().join("store");
        std::fs::create_dir_all(&store).unwrap();
        let climbing = store.join("gone/../../escape");
        assert_eq!(inside_store(&climbing, &store), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_inside_the_store_is_judged_by_where_it_leads() {
        let dir = TempDir::new().unwrap();
        let store = dir.path().join("store");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, store.join("escape")).unwrap();
        assert_eq!(inside_store(&store.join("escape/abc"), &store), None);
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&store, &alias).unwrap();
        let view = store.canonicalize().unwrap().join("abc");
        assert_eq!(inside_store(&alias.join("abc"), &store), Some(view));
    }
}
