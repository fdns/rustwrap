use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

const FIXED_SANDBOX_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

struct TestEnv {
    root: PathBuf,
    home: PathBuf,
    workspace: PathBuf,
}

impl TestEnv {
    fn new(label: &str) -> Self {
        Self::create(label, false)
    }

    fn with_workspace_inside_home(label: &str) -> Self {
        Self::create(label, true)
    }

    fn create(label: &str, workspace_inside_home: bool) -> Self {
        let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let raw_root = std::env::temp_dir().join(format!(
            "rustwrap-e2e-{label}-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&raw_root).expect("create test root");
        let root = fs::canonicalize(&raw_root).expect("canonicalize test root");
        let home = root.join("home");
        fs::create_dir_all(&home).expect("create test home");
        let workspace = if workspace_inside_home {
            home.join("project")
        } else {
            root.join("project")
        };
        fs::create_dir_all(&workspace).expect("create test workspace");
        Self {
            root,
            home,
            workspace,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustwrap"));
        command.current_dir(&self.workspace);
        command.env_clear();
        command.env("HOME", &self.home);
        command.env("PATH", "/usr/local/bin:/usr/bin:/bin");
        command.env("USER", "rustwrap-test");
        command.env("LOGNAME", "rustwrap-test");
        command.env("SHELL", "/bin/sh");
        command.env("TERM", "xterm");
        command.env("LANG", "C.UTF-8");
        command.args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run rustwrap")
    }

    fn run_ok(&self, args: &[&str]) -> Output {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "rustwrap failed with {}\nargs: {args:?}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn path<'a>(&self, path: &'a Path) -> &'a str {
        path.to_str().expect("test paths must be UTF-8")
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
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

fn require_bwrap(test_name: &str) -> bool {
    if bwrap_usable() {
        true
    } else {
        eprintln!(
            "skipping {test_name}: Bubblewrap user/PID namespaces are not available on this host"
        );
        false
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn host_executable(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(name))
        .find(|candidate| {
            fs::metadata(candidate).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
        .and_then(|candidate| fs::canonicalize(candidate).ok())
}

fn wait_for_file(child: &mut Child, path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if path.exists() {
            return;
        }
        if let Some(status) = child.try_wait().expect("poll wrapper") {
            panic!(
                "wrapper exited before '{}' was created: {status}",
                path.display()
            );
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("wrapper did not create '{}'", path.display());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn workspace_writes_persist_to_the_host() {
    if !require_bwrap("workspace_writes_persist_to_the_host") {
        return;
    }
    let environment = TestEnv::new("workspace-writes");

    let output = environment.run_ok(&[
        "exec",
        "--",
        "sh",
        "-c",
        "mkdir -p nested && printf hello > made.txt && printf world > nested/inside.txt && cat made.txt",
    ]);

    assert_eq!(String::from_utf8_lossy(&output.stdout), "hello");
    assert_eq!(
        fs::read_to_string(environment.workspace.join("made.txt")).unwrap(),
        "hello"
    );
    assert_eq!(
        fs::read_to_string(environment.workspace.join("nested/inside.txt")).unwrap(),
        "world"
    );
}

#[test]
fn workspace_inside_home_is_mounted_after_the_synthetic_home() {
    if !require_bwrap("workspace_inside_home_is_mounted_after_the_synthetic_home") {
        return;
    }
    let environment = TestEnv::with_workspace_inside_home("workspace-in-home");
    fs::create_dir_all(environment.home.join(".ssh")).unwrap();
    fs::write(environment.home.join(".ssh/id_test"), "host home canary").unwrap();

    let output = environment.run_ok(&[
        "exec",
        "--",
        "sh",
        "-c",
        "test ! -e \"$HOME/.ssh/id_test\" && printf nested > nested.txt && pwd",
    ]);

    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        environment.path(&environment.workspace)
    );
    assert_eq!(
        fs::read_to_string(environment.workspace.join("nested.txt")).unwrap(),
        "nested"
    );
}

#[test]
fn host_home_siblings_and_sensitive_paths_are_hidden() {
    if !require_bwrap("host_home_siblings_and_sensitive_paths_are_hidden") {
        return;
    }
    let environment = TestEnv::new("hidden");
    let home_canary = environment.home.join(".ssh/id_test");
    fs::create_dir_all(home_canary.parent().unwrap()).unwrap();
    fs::write(&home_canary, "host home canary").unwrap();
    let sibling = environment.root.join("sibling.txt");
    fs::write(&sibling, "outside the workspace").unwrap();
    let host_pid = std::process::id().to_string();

    let script = r#"
        set -eu
        test -w "$HOME"
        test ! -e "$HOME/.ssh/id_test"
        test ! -e "$1"
        test ! -e /etc/shadow
        test ! -e /etc/gshadow
        test ! -e /run
        test ! -e /run/docker.sock
        test ! -e /var/run/docker.sock
        test ! -e "/proc/$2"
        echo isolated
    "#;
    let output = environment.run_ok(&[
        "exec",
        "--",
        "sh",
        "-c",
        script,
        "sh",
        environment.path(&sibling),
        &host_pid,
    ]);

    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "isolated");
    assert!(environment.workspace.is_dir());
    assert!(home_canary.is_file());
}

#[test]
fn tmp_is_private_and_host_tmp_is_not_exposed() {
    if !require_bwrap("tmp_is_private_and_host_tmp_is_not_exposed") {
        return;
    }
    let environment = TestEnv::new("tmp");
    let host_tmp_canary = environment.root.join("host-tmp-canary");
    fs::write(&host_tmp_canary, "host /tmp content").unwrap();
    let private_name = format!(
        "{}-sandbox-private",
        environment
            .root
            .file_name()
            .expect("test root has a name")
            .to_string_lossy()
    );
    let private_path = format!("/tmp/{private_name}");

    let script = "set -eu; test ! -e \"$1\"; printf private > \"$2\"; test -w /tmp";
    let output = environment.run(&[
        "exec",
        "--",
        "sh",
        "-c",
        script,
        "sh",
        environment.path(&host_tmp_canary),
        &private_path,
    ]);

    let leaked = Path::new("/tmp").join(&private_name).exists();
    let _ = fs::remove_file(Path::new("/tmp").join(&private_name));
    assert!(
        output.status.success(),
        "sandbox command failed: {}",
        stderr(&output)
    );
    assert!(!leaked, "sandbox write to /tmp appeared in host /tmp");
}

#[test]
fn environment_is_rebuilt_from_an_allowlist() {
    if !require_bwrap("environment_is_rebuilt_from_an_allowlist") {
        return;
    }
    let environment = TestEnv::new("environment");
    let output = environment
        .command(&["exec", "--", "env"])
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("SSH_AUTH_SOCK", "/tmp/host-ssh-agent.sock")
        .env("DISPLAY", ":99")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/host-dbus")
        .env("XDG_RUNTIME_DIR", "/tmp/host-xdg-runtime")
        .env("RUSTWRAP_TEST_SECRET", "must-not-leak")
        .env("LD_PRELOAD", "/tmp/must-not-preload.so")
        .env("AWS_SECRET_ACCESS_KEY", "must-not-leak")
        .output()
        .expect("run rustwrap");

    assert!(
        output.status.success(),
        "rustwrap failed: {}",
        stderr(&output)
    );
    let stdout = String::from_utf8(output.stdout).expect("env output is UTF-8");
    let variables: BTreeMap<String, String> = stdout
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();

    let expected = BTreeMap::from([
        (
            "HOME".to_owned(),
            environment.path(&environment.home).to_owned(),
        ),
        ("LANG".to_owned(), "C.UTF-8".to_owned()),
        ("LOGNAME".to_owned(), "rustwrap-test".to_owned()),
        ("PATH".to_owned(), FIXED_SANDBOX_PATH.to_owned()),
        (
            "PWD".to_owned(),
            environment.path(&environment.workspace).to_owned(),
        ),
        ("SHELL".to_owned(), "/bin/sh".to_owned()),
        ("TERM".to_owned(), "xterm".to_owned()),
        ("TMPDIR".to_owned(), "/tmp".to_owned()),
        ("USER".to_owned(), "rustwrap-test".to_owned()),
    ]);
    assert_eq!(variables, expected);
}

#[test]
fn missing_rust_warns_without_failing_the_command() {
    if !require_bwrap("missing_rust_warns_without_failing_the_command") {
        return;
    }
    let environment = TestEnv::new("missing-rust-warning");
    let only_bwrap = environment.root.join("only-bwrap");
    fs::create_dir_all(&only_bwrap).unwrap();
    symlink(
        host_executable("bwrap").expect("the host test already requires bwrap"),
        only_bwrap.join("bwrap"),
    )
    .unwrap();

    let output = environment
        .command(&["exec", "--", "sh", "-c", "printf ran"])
        .env("PATH", &only_bwrap)
        .output()
        .expect("run rustwrap");
    assert!(
        output.status.success(),
        "missing Rust must not fail the command: {}",
        stderr(&output)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ran");
    let diagnostic = stderr(&output);
    assert!(diagnostic.contains("warning"), "{diagnostic:?}");
    assert!(diagnostic.contains("Rust is unavailable"), "{diagnostic:?}");
}

#[test]
fn git_identity_files_are_exposed_read_only_without_credentials() {
    if !require_bwrap("git_identity_files_are_exposed_read_only_without_credentials") {
        return;
    }
    let environment = TestEnv::new("git-config");
    fs::write(
        environment.home.join(".gitconfig"),
        "[user]\n\tname = Rustwrap Test\n",
    )
    .unwrap();
    fs::create_dir_all(environment.home.join(".config/git")).unwrap();
    fs::write(
        environment.home.join(".config/git/config"),
        "[user]\n\temail = rustwrap@example.invalid\n",
    )
    .unwrap();
    fs::write(
        environment.home.join(".git-credentials"),
        "https://example.invalid\n",
    )
    .unwrap();
    fs::create_dir_all(environment.home.join(".ssh")).unwrap();
    fs::write(environment.home.join(".ssh/id_test"), "secret\n").unwrap();

    let output = environment.run_ok(&[
        "exec",
        "--",
        "sh",
        "-c",
        r#"
        set -eu
        test -r "$HOME/.gitconfig"
        test -r "$HOME/.config/git/config"
        if (printf probe >> "$HOME/.gitconfig") 2>/dev/null; then exit 91; fi
        if (printf probe >> "$HOME/.config/git/config") 2>/dev/null; then exit 92; fi
        test ! -e "$HOME/.git-credentials"
        test ! -e "$HOME/.ssh/id_test"
        printf ok
        "#,
    ]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ok");
    assert_eq!(
        fs::read_to_string(environment.home.join(".gitconfig")).unwrap(),
        "[user]\n\tname = Rustwrap Test\n"
    );
    assert_eq!(
        fs::read_to_string(environment.home.join(".config/git/config")).unwrap(),
        "[user]\n\temail = rustwrap@example.invalid\n"
    );
}

#[test]
fn environment_values_never_appear_in_bubblewrap_argv() {
    if !require_bwrap("environment_values_never_appear_in_bubblewrap_argv") {
        return;
    }
    let environment = TestEnv::new("environment-argv");
    let secret = format!("sk-live-rustwrap-e2e-secret-{}", std::process::id());
    let ready = environment.workspace.join("ready");
    let child_env = environment.workspace.join("child-env.txt");
    let script = "env > child-env.txt; touch ready; sleep 30";

    let mut child = environment
        .command(&["exec", "--", "sh", "-c", script])
        .env("TZ", &secret)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rustwrap");
    wait_for_file(&mut child, &ready);

    let cmdline = fs::read(format!("/proc/{}/cmdline", child.id()))
        .expect("read the running Bubblewrap command line");
    let arguments: Vec<&[u8]> = cmdline
        .split(|byte| *byte == 0)
        .filter(|argument| !argument.is_empty())
        .collect();
    let contains_argument = |needle: &[u8]| arguments.contains(&needle);
    let contains_value = arguments.iter().any(|argument| {
        argument
            .windows(secret.len())
            .any(|window| window == secret.as_bytes())
    });

    assert!(
        !contains_argument(b"--setenv"),
        "Bubblewrap argv still contains --setenv"
    );
    assert!(
        !contains_argument(b"--clearenv"),
        "Bubblewrap argv still contains --clearenv"
    );
    assert!(
        !contains_argument(b"TZ"),
        "the environment variable name is present in Bubblewrap argv"
    );
    assert!(
        !contains_value,
        "the secret-like environment value is present in Bubblewrap argv"
    );
    let observed = fs::read_to_string(&child_env).expect("read the child's environment dump");
    assert_eq!(
        observed.lines().find_map(|line| line.strip_prefix("TZ=")),
        Some(secret.as_str()),
        "the child did not receive the environment value"
    );

    child.kill().expect("kill wrapper");
    child.wait().expect("reap wrapper");
}

#[test]
fn exit_status_is_propagated_and_missing_commands_fail() {
    if !require_bwrap("exit_status_is_propagated_and_missing_commands_fail") {
        return;
    }
    let environment = TestEnv::new("exit-status");

    let output = environment.run(&["exec", "--", "sh", "-c", "exit 37"]);
    assert_eq!(output.status.code(), Some(37));

    let missing = "rustwrap-command-that-does-not-exist";
    let output = environment.run(&["exec", "--", missing]);
    assert!(!output.status.success());
    assert_ne!(output.status.code(), Some(0));
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.contains(missing),
        "missing-command diagnostic was: {diagnostic:?}"
    );
}

#[test]
fn killing_the_wrapper_cleans_up_the_sandbox() {
    if !require_bwrap("killing_the_wrapper_cleans_up_the_sandbox") {
        return;
    }
    let environment = TestEnv::new("cleanup");
    let ready = environment.workspace.join("ready");
    let marker = environment.workspace.join("marker");
    let script = "touch \"$1\"; sleep 1.5; touch \"$2\"";

    let mut child: Child = environment
        .command(&[
            "exec",
            "--",
            "sh",
            "-c",
            script,
            "sh",
            environment.path(&ready),
            environment.path(&marker),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rustwrap");

    wait_for_file(&mut child, &ready);

    child.kill().expect("kill wrapper");
    child.wait().expect("reap wrapper");
    thread::sleep(Duration::from_millis(2000));

    assert!(
        !marker.exists(),
        "a process in the sandbox survived after its wrapper was killed"
    );
}

#[test]
fn unsafe_workspaces_are_refused_before_launch() {
    let environment = TestEnv::new("guard");
    let cases = [
        ("/", "filesystem root"),
        ("/etc", "critical system"),
        (environment.path(&environment.home), "home directory"),
    ];

    for (directory, expected) in cases {
        let output = environment
            .command(&["exec", "--", "sh", "-c", "exit 99"])
            .current_dir(directory)
            .output()
            .expect("run rustwrap");
        assert!(
            !output.status.success(),
            "workspace {directory} should be refused"
        );
        assert_ne!(output.status.code(), Some(99));
        let diagnostic = stderr(&output);
        assert!(
            diagnostic.contains(expected),
            "workspace {directory} diagnostic was: {diagnostic:?}"
        );
    }
}

#[test]
fn missing_bubblewrap_fails_closed_without_running_the_command() {
    let environment = TestEnv::new("missing-bwrap");
    let marker = environment.workspace.join("marker");
    let empty_path = environment.root.join("empty-path");
    fs::create_dir_all(&empty_path).unwrap();

    let output = environment
        .command(&["exec", "--", "/bin/sh", "-c", "touch marker"])
        .env("PATH", &empty_path)
        .output()
        .expect("run rustwrap");

    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(1));
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.contains("bubblewrap") && diagnostic.contains("PATH"),
        "unexpected missing-bwrap diagnostic: {diagnostic:?}"
    );
    assert!(
        !marker.exists(),
        "the command ran even though Bubblewrap could not be found"
    );
}

#[test]
fn unknown_sandbox_is_rejected_without_running_the_command() {
    let environment = TestEnv::new("unknown-sandbox");
    let marker = environment.workspace.join("marker");

    let output = environment.run(&[
        "--sandbox",
        "docker",
        "exec",
        "--",
        "/bin/sh",
        "-c",
        "touch marker",
    ]);

    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(2));
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.contains("unknown sandbox backend 'docker'"),
        "unexpected diagnostic: {diagnostic:?}"
    );
    assert!(
        !marker.exists(),
        "the command ran even though the backend name was unknown"
    );
}

#[test]
fn help_and_version_do_not_launch_a_sandbox() {
    let environment = TestEnv::new("help");

    let help = environment.run(&["--help"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("USAGE:"));

    let version = environment.run(&["--version"]);
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).starts_with("rustwrap "));
}

#[test]
fn workspace_permissions_do_not_block_the_sandbox() {
    if !require_bwrap("workspace_permissions_do_not_block_the_sandbox") {
        return;
    }
    let environment = TestEnv::new("permissions");
    let file = environment.workspace.join("mode.txt");
    fs::write(&file, "mode").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();

    environment.run_ok(&["exec", "--", "sh", "-c", "touch writable.txt"]);

    assert!(environment.workspace.join("writable.txt").is_file());
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o640
    );
}
