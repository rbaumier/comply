//! A `CARGO_HOME` of a test's own.
//! comply runs rustup and cargo-shear only from one.
//! Only some test crates include this file.

use std::path::Path;

/// Links the real `tools` into the `bin` of `home`.
pub fn with_tools(home: &Path, tools: &[&str]) {
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).expect("failed to create a CARGO_HOME");
    for tool in tools {
        let real = crate::common::cargo_home().join("bin").join(tool);
        std::os::unix::fs::symlink(real, bin.join(tool)).expect("failed to link a tool");
    }
}
