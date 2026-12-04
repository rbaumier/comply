//! Git for tests, blind to the variables a hook sets.
//! Only some test crates include this file.

/// `git`, without the `GIT_*` variables of this process.
/// Under a hook, a test stays in its own repository.
pub fn command() -> std::process::Command {
    let mut command = std::process::Command::new("git");
    for key in crate::common::hook_vars() {
        command.env_remove(key);
    }
    command
}
