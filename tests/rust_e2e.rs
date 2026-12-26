use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct TestEnv {
    root: PathBuf,
    home: PathBuf,
    workspace: PathBuf,
    cargo_home: PathBuf,
    rustup_home: PathBuf,
    host_path: OsString,
}

impl TestEnv {
    fn new(label: &str) -> Option<Self> {
        let host_rust = HostRust::discover()?;
        Some(Self::create(
            label,
            host_rust.rustup_home,
            host_rust.host_path,
        ))
    }

    fn new_with_fixture_rustup(label: &str) -> Option<Self> {
        let host_path = env::var_os("PATH")?;
        let cargo = find_host_executable("cargo", &host_path)?;
        find_host_executable("rustc", &host_path)?;
        let rustup = find_host_executable("rustup", &host_path)?;
        if cargo.parent() != rustup.parent() {
            return None;
        }

        let mut environment = Self::create(label, PathBuf::new(), host_path);
        environment.rustup_home = install_rustup_fixture(&environment.root.join("fixture-rustup"));
        Some(environment)
    }

    fn create(label: &str, rustup_home: PathBuf, host_path: OsString) -> Self {
        let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let raw_root = env::temp_dir().join(format!(
            "rustwrap-rust-e2e-{label}-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&raw_root).expect("create test root");
        let root = fs::canonicalize(&raw_root).expect("canonicalize test root");
        let home = root.join("home");
        let workspace = root.join("workspace");
        let cargo_home = root.join("cargo-home");
        for directory in [&home, &workspace, &cargo_home] {
            fs::create_dir_all(directory).expect("create test directory");
        }
        Self {
            root,
            home,
            workspace,
            cargo_home,
            rustup_home,
            host_path,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustwrap"));
        command.current_dir(&self.workspace).env_clear();
        command.env("HOME", &self.home);
        command.env("PATH", &self.host_path);
        command.env("CARGO_HOME", &self.cargo_home);
        command.env("RUSTUP_HOME", &self.rustup_home);
        command.env("USER", "rustwrap-test");
        command.env("LOGNAME", "rustwrap-test");
        command.env("SHELL", "/bin/sh");
        command.env("TERM", "xterm");
        command.env("LANG", "C.UTF-8");
        command.args(args);
        command
    }

    fn write_project(&self) {
        fs::create_dir_all(self.workspace.join("src")).expect("create source directory");
        fs::write(
            self.workspace.join("Cargo.toml"),
            "[package]\nname = \"rustwrap-rust-probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write Cargo.toml");
        fs::write(
            self.workspace.join("src/main.rs"),
            "fn main() {\n    println!(\"rustwrap rust probe\");\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn arithmetic_works() {\n        assert_eq!(2 + 2, 4);\n    }\n}\n",
        )
        .expect("write source file");
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn install_rustup_fixture(rustup_home: &Path) -> PathBuf {
    let toolchain = rustup_home.join("toolchains/stable-placeholder/bin");
    fs::create_dir_all(&toolchain).expect("create fixture toolchain");
    let cargo = toolchain.join("cargo");
    fs::write(&cargo, "#!/bin/sh\nexit 0\n").expect("write fixture cargo");
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))
        .expect("make fixture cargo executable");
    fs::write(
        rustup_home.join("settings.toml"),
        "version = \"12\"\ndefault_toolchain = \"stable-placeholder\"\nprofile = \"default\"\n",
    )
    .expect("write fixture settings");
    rustup_home.to_path_buf()
}

struct HostRust {
    rustup_home: PathBuf,
    host_path: OsString,
}

impl HostRust {
    fn discover() -> Option<Self> {
        let host_path = env::var_os("PATH")?;
        for tool in ["cargo", "rustc", "cargo-fmt", "cargo-clippy"] {
            find_host_executable(tool, &host_path)?;
        }
        let rustup_home = rustup_home_from_process()?;
        Some(Self {
            rustup_home,
            host_path,
        })
    }
}

fn find_host_executable(name: &str, path: &OsString) -> Option<PathBuf> {
    env::split_paths(path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(name))
        .find(|candidate| {
            fs::metadata(candidate).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
        .and_then(|candidate| fs::canonicalize(candidate).ok())
}

fn rustup_home_from_process() -> Option<PathBuf> {
    let raw = match env::var_os("RUSTUP_HOME") {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            if !path.is_absolute() {
                return None;
            }
            path
        }
        _ => PathBuf::from(env::var_os("HOME")?).join(".rustup"),
    };
    let rustup_home = fs::canonicalize(raw).ok()?;
    let toolchains = fs::read_dir(rustup_home.join("toolchains")).ok()?;
    if toolchains.flatten().any(|entry| entry.path().is_dir()) {
        Some(rustup_home)
    } else {
        None
    }
}

fn bwrap_usable() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Command::new("bwrap")
            .args([
                "--unshare-user",
                "--unshare-pid",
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

fn output_details(output: &Output) -> String {
    format!(
        "status: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn rust_tools_build_and_test_with_a_temporary_cargo_home() {
    if !bwrap_usable() {
        eprintln!("skipping rust E2E: nested Bubblewrap is unavailable");
        return;
    }
    let Some(environment) = TestEnv::new("rust-tools") else {
        eprintln!("skipping rust E2E: no usable Rustup/Cargo toolchain was found on the host");
        return;
    };
    environment.write_project();

    let script = r#"
        set -eu
        if test -w "$RUSTUP_HOME"; then echo "RUSTUP_HOME is writable" >&2; exit 91; fi
        if test -w "$RUSTUP_HOME/toolchains"; then echo "toolchains are writable" >&2; exit 92; fi
        cargo --version
        rustc --version
        cargo fmt --version
        cargo clippy --version
        cargo build --offline
        cargo test --offline
        test -w "$CARGO_HOME"
        printf probe > "$CARGO_HOME/.rustwrap-write-probe"
    "#;
    let output = environment
        .command(&["exec", "--", "sh", "-c", script])
        .output()
        .expect("run rustwrap");
    assert!(
        output.status.success(),
        "sandboxed Rust commands failed:\n{}",
        output_details(&output)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("rustwrap: warning:"),
        "unexpected rustwrap warning for a complete Rust setup:\n{stderr}"
    );
    assert!(
        environment
            .workspace
            .join("target/debug/rustwrap-rust-probe")
            .is_file(),
        "Cargo's target output did not land in the workspace"
    );
    assert!(
        environment.workspace.join("Cargo.lock").is_file(),
        "Cargo did not write Cargo.lock into the workspace"
    );
    assert!(
        environment.cargo_home.join(".package-cache").is_file(),
        "Cargo did not use the temporary Cargo home"
    );
    assert!(
        environment
            .cargo_home
            .join(".rustwrap-write-probe")
            .is_file(),
        "the Cargo home mount was not writable"
    );
    assert!(
        !environment
            .rustup_home
            .join(".rustwrap-write-probe")
            .exists(),
        "the real Rustup home was unexpectedly modified"
    );
}

#[test]
fn rustup_mutations_fail_cleanly_when_rustup_home_is_read_only() {
    if !bwrap_usable() {
        eprintln!("skipping rustup read-only E2E: nested Bubblewrap is unavailable");
        return;
    }
    let Some(environment) = TestEnv::new_with_fixture_rustup("rustup-readonly") else {
        eprintln!("skipping rustup read-only E2E: no host Cargo/Rustup shims were found");
        return;
    };
    let settings_path = environment.rustup_home.join("settings.toml");
    let original_settings = fs::read(&settings_path).expect("read fixture settings");

    let script = r#"
        set -eu
        if test -w "$RUSTUP_HOME"; then echo "RUSTUP_HOME is writable" >&2; exit 91; fi
        set +e
        rustup set profile minimal > "$HOME/rustup.out" 2> "$HOME/rustup.err"
        status=$?
        set -e
        if test "$status" -eq 0; then echo "Rustup unexpectedly mutated the read-only home" >&2; exit 92; fi
        if ! grep -Eqi 'read-only|read only|permission denied|operation not permitted' "$HOME/rustup.err"; then
            cat "$HOME/rustup.err" >&2
            exit 93
        fi
        printf readonly-failure
    "#;
    let output = environment
        .command(&["exec", "--", "sh", "-c", script])
        .output()
        .expect("run rustwrap");
    assert!(
        output.status.success(),
        "rustup should fail cleanly against a read-only home:\n{}",
        output_details(&output)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "readonly-failure");
    assert_eq!(
        fs::read(&settings_path).expect("read fixture settings after rustup"),
        original_settings,
        "the fixture Rustup settings changed despite the read-only mount"
    );
}
