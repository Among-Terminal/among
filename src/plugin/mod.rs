//! Out-of-process plugins.
//!
//! A plugin is a child process speaking newline-delimited JSON. It is never
//! loaded into this process, and that is the whole point: a plugin that
//! segfaults takes only itself down, while the live terminals — which hold the
//! user's running work — stay up.
//!
//! The cost is a process spawn per plugin and a messaging round trip, both of
//! which are invisible next to the work a status plugin actually does.

mod admission;
pub(crate) mod data;
pub mod development;
pub mod host;
pub mod install;
pub mod inventory;
pub mod managed;
pub mod manifest;
pub mod origin;
mod process;
pub mod protocol;
pub mod sandbox;
pub mod schema;
mod transport;

#[cfg(test)]
pub(crate) fn fixture_evidence() -> Option<std::path::PathBuf> {
    std::env::var_os("AMONG_CHECK_ROOT")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
}

#[cfg(test)]
pub(crate) struct FixtureRoot {
    path: std::path::PathBuf,
    temporary: bool,
}

#[cfg(test)]
impl FixtureRoot {
    fn new(prefix: &str) -> Self {
        use std::os::unix::fs::DirBuilderExt;
        let evidence = fixture_evidence();
        let temporary = evidence.is_none();
        let base = evidence.unwrap_or_else(std::env::temp_dir);
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join(format!("{prefix}-{}", glib::uuid_string_random()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self { path, temporary }
    }
}

#[cfg(test)]
impl Drop for FixtureRoot {
    fn drop(&mut self) {
        if self.temporary {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

pub use protocol::{Context, EventKind, IncomingSummary, TerminalInfo};
