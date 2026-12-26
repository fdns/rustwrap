use crate::utils::{TestRoot, host_executable, require_bwrap, rustwrap_command, skip, write_file};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct TestEnv {
    root: TestRoot,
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
        let cargo = host_executable("cargo")?;
        host_executable("rustc")?;
        let rustup = host_executable("rustup")?;
        if cargo.parent() != rustup.parent() {
            return None;
        }

        let mut environment = Self::create(label, PathBuf::new(), host_path);
        environment.rustup_home =
            install_rustup_fixture(&environment.root.path().join("fixture-rustup"));
        Some(environment)
    }

    fn create(label: &str, rustup_home: PathBuf, host_path: OsString) -> Self {
        let root = TestRoot::new(label);
        let home = root.dir("home");
        let workspace = root.dir("workspace");
        let cargo_home = root.dir("cargo-home");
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
        let mut command = rustwrap_command(
            &self.home,
            &self.workspace,
            self.host_path.as_os_str(),
            args,
        );
        command.env("CARGO_HOME", &self.cargo_home);
        command.env("RUSTUP_HOME", &self.rustup_home);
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

fn install_rustup_fixture(rustup_home: &Path) -> PathBuf {
    write_file(
        rustup_home,
        "toolchains/stable-placeholder/bin/cargo",
        "#!/bin/sh\nexit 0\n",
        0o755,
    );
    write_file(
        rustup_home,
        "settings.toml",
        "version = \"12\"\ndefault_toolchain = \"stable-placeholder\"\nprofile = \"default\"\n",
        0o644,
    );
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
            host_executable(tool)?;
        }
        let rustup_home = rustup_home_from_process()?;
        Some(Self {
            rustup_home,
            host_path,
        })
    }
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
    if !require_bwrap("rust_tools_build_and_test_with_a_temporary_cargo_home") {
        return;
    }
    let Some(environment) = TestEnv::new("rust-tools") else {
        skip(
            "rust_tools_build_and_test_with_a_temporary_cargo_home",
            "no usable Rustup/Cargo toolchain was found on the host",
        );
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
    if !require_bwrap("rustup_mutations_fail_cleanly_when_rustup_home_is_read_only") {
        return;
    }
    let Some(environment) = TestEnv::new_with_fixture_rustup("rustup-readonly") else {
        skip(
            "rustup_mutations_fail_cleanly_when_rustup_home_is_read_only",
            "no host Cargo/Rustup shims were found",
        );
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
