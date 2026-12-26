use std::env;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

/// Minimal host PATH used by integration tests that need only system tools.
pub(crate) const MINIMAL_HOST_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// A unique, canonical temporary directory that removes itself on drop.
pub(crate) struct TestRoot {
    path: PathBuf,
}

impl TestRoot {
    pub(crate) fn new(label: &str) -> Self {
        let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let raw = env::temp_dir().join(format!(
            "rustwrap-e2e-{label}-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&raw).expect("create test root");
        let path = fs::canonicalize(&raw).expect("canonicalize test root");
        Self { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn dir(&self, name: &str) -> PathBuf {
        let path = self.path.join(name);
        fs::create_dir_all(&path).expect("create test directory");
        path
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Build a rustwrap child with the common env-cleared test baseline.
///
/// Suites add their own variables and override the baseline where their
/// scenario needs a different PATH, shell, terminal, or timezone.
pub(crate) fn rustwrap_command(
    home: &Path,
    workspace: &Path,
    path: &OsStr,
    args: &[&str],
) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rustwrap"));
    command.current_dir(workspace);
    command.env_clear();
    command.env("HOME", home);
    command.env("PATH", path);
    command.env("USER", "rustwrap-test");
    command.env("LOGNAME", "rustwrap-test");
    command.env("SHELL", "/bin/sh");
    command.env("TERM", "xterm");
    command.env("LANG", "C.UTF-8");
    command.args(args);
    command
}

/// Find an executable on the host's current PATH, ignoring relative entries.
pub(crate) fn host_executable(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(name))
        .find(|candidate| {
            fs::metadata(candidate).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
        .and_then(|candidate| fs::canonicalize(candidate).ok())
}

fn bwrap_usable() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Command::new("bwrap")
            .args([
                "--unshare-user",
                "--unshare-pid",
                "--unshare-uts",
                "--unshare-cgroup-try",
                "--unshare-ipc",
                "--die-with-parent",
                "--ro-bind",
                "/",
                "/",
                "--",
                "/bin/true",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

/// Return true when this host can run the sandbox tests.
pub(crate) fn require_bwrap(test_name: &str) -> bool {
    if bwrap_usable() {
        true
    } else {
        skip(
            test_name,
            "Bubblewrap with the required user, PID, UTS, cgroup, and IPC namespaces is \
             unavailable on this host",
        );
        false
    }
}

/// Report that a test cannot run in this environment and return from it.
pub(crate) fn skip(test_name: &str, reason: &str) {
    eprintln!("skipping {test_name}: {reason}");
}

/// Write a fixture file relative to `root` and set its mode.
pub(crate) fn write_file(root: &Path, relative: &str, contents: &str, mode: u32) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().expect("file has parent")).expect("create parent");
    fs::write(&path, contents).expect("write fixture file");
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("set fixture mode");
}

/// Write an executable fixture file at an already-created parent path.
pub(crate) fn write_executable(path: &Path, contents: &str) {
    fs::write(path, contents).expect("write executable");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("set executable mode");
}
