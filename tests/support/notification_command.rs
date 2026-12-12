use std::path::{Path, PathBuf};

/// Keep explicitly requested evidence and the command suite's documented
/// default archive. Every other run owns only its newly created directory.
pub struct Evidence {
    pub root: PathBuf,
    keep: bool,
}

impl Evidence {
    pub fn new(prefix: &str, archive: Option<PathBuf>) -> Self {
        use std::os::unix::fs::DirBuilderExt;
        use std::time::{SystemTime, UNIX_EPOCH};

        let destination = std::env::var_os("AMONG_COMMAND_TEST_ROOT")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or(archive);
        let keep = destination.is_some();
        let parent = destination.unwrap_or_else(std::env::temp_dir);
        std::fs::create_dir_all(&parent).unwrap();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = parent.join(format!("{prefix}-{}-{stamp}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        if keep {
            println!("{prefix} command evidence: {}", root.display());
        }
        Self { root, keep }
    }
}

impl Drop for Evidence {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

pub fn compile_fixture(root: &Path) -> PathBuf {
    let executable = root.join("notification-command-fixture");
    let output = std::process::Command::new("rustc")
        .args(["--edition=2021", "-O"])
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/notification-command.rs"))
        .arg("-o")
        .arg(&executable)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "fixture compilation: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // the ignored native check runs under an environment without the compiler.
    // cache only this synthetic executable beside the Cargo test binaries.
    let cache = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("notification-command-fixture");
    std::fs::copy(&executable, cache).unwrap();
    executable
}
