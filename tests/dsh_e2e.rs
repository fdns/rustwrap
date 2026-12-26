use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct TestEnv {
    root: PathBuf,
    home: PathBuf,
    workspace: PathBuf,
    host_dsh: PathBuf,
    state: PathBuf,
    host_path: OsString,
}

impl TestEnv {
    fn new(label: &str) -> Self {
        let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let raw_root = env::temp_dir().join(format!(
            "rustwrap-dsh-e2e-{label}-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&raw_root).expect("create test root");
        let root = fs::canonicalize(&raw_root).expect("canonicalize test root");
        let home = root.join("home");
        let workspace = root.join("workspace");
        let host_dsh = root.join("host-dsh");
        let state = root.join("state");
        for directory in [&home, &workspace, &host_dsh, &state] {
            fs::create_dir_all(directory).expect("create test directory");
        }
        Self {
            root,
            home,
            workspace,
            host_dsh,
            state,
            host_path: env::var_os("PATH").unwrap_or_default(),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustwrap"));
        command.current_dir(&self.workspace).env_clear();
        command.env("HOME", &self.home);
        command
            .env("USER", "rustwrap-test")
            .env("LOGNAME", "rustwrap-test");
        command.env("SHELL", "/bin/bash");
        command.env("TERM", "xterm-256color");
        command.env("LANG", "C.UTF-8");
        command.env("TZ", "UTC");
        command.env("XDG_STATE_HOME", &self.state);
        command.env("DSH_HOME", &self.host_dsh);
        command.env("PATH", &self.host_path);
        command.args(args);
        command
    }

    fn populate_host_fixture(&self) {
        write_file(&self.host_dsh, "AGENTS.md", "test instructions\n", 0o644);
        write_file(
            &self.host_dsh,
            "profiles/web/cordis.patch.yml",
            "- id: test-setting\n",
            0o644,
        );
        write_file(
            &self.host_dsh,
            "sessions/session-canary.jsonl",
            "host history must stay out\n",
            0o600,
        );
        write_file(
            &self.host_dsh,
            "storages/canary",
            "host projection\n",
            0o600,
        );
        write_file(&self.home, ".ssh/id_test", "host home canary\n", 0o600);
    }

    fn private_dsh_home(&self) -> PathBuf {
        let workspaces = self.state.join("rustwrap/workspaces");
        let entries = fs::read_dir(&workspaces).expect("read rustwrap workspace states");
        for entry in entries.flatten() {
            let directory = entry.path();
            let record = directory.join("workspace");
            if fs::metadata(&record).is_ok_and(|metadata| metadata.is_file())
                && fs::read(&record).expect("read workspace state record")
                    == self.workspace.as_os_str().as_bytes()
            {
                return directory.join("dsh");
            }
        }
        panic!("no private state directory found for the test workspace");
    }

    fn sandbox_dsh_home(&self) -> PathBuf {
        self.home.join(".dsh")
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_file(root: &Path, relative: &str, contents: &str, mode: u32) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().expect("file has parent")).expect("create parent");
    fs::write(&path, contents).expect("write fixture file");
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("set fixture mode");
}

fn write_executable(path: &Path, contents: &str) {
    fs::write(path, contents).expect("write executable");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("set executable mode");
}

fn on_path(name: &str) -> bool {
    let Some(path) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path).any(|directory| {
        directory.is_absolute()
            && fs::metadata(directory.join(name)).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
    })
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

fn skip_if_unavailable(test_name: &str, require_real_dsh: bool) -> bool {
    if !bwrap_usable() {
        eprintln!("skipping {test_name}: nested Bubblewrap is unavailable");
        return true;
    }
    if !on_path("node") {
        eprintln!("skipping {test_name}: Node is not on the host PATH");
        return true;
    }
    if require_real_dsh && !on_path("dsh") {
        eprintln!("skipping {test_name}: DSH is not on the host PATH");
        return true;
    }
    false
}

fn js_string(path: &Path) -> String {
    let mut escaped = String::from("\"");
    for character in path.to_string_lossy().chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    escaped
}

struct HostRust {
    rustup_home: PathBuf,
}

fn find_host_tool(name: &str) -> Option<PathBuf> {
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

fn host_rust() -> Option<HostRust> {
    find_host_tool("cargo")?;
    find_host_tool("rustc")?;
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
        Some(HostRust { rustup_home })
    } else {
        None
    }
}

fn install_fixture_dsh(environment: &TestEnv, api_canary: &str, probe_rust: bool) -> PathBuf {
    let install = environment.root.join("fixture-dsh");
    let node_modules = install.join("node_modules");
    let package = node_modules.join("@deepseek-ai/dsh");
    fs::create_dir_all(package.join("lib")).expect("create fixture package");
    fs::create_dir_all(node_modules.join(".bin")).expect("create fixture bin");

    let script = r#"
const fs = require('fs');
const path = require('path');
const childProcess = require('child_process');
const dshHome = process.env.DSH_HOME || '';
const rows = [];
function add(name, value) { rows.push(name + '=' + value); }
add('dsh_home', dshHome);
add('permission', process.env.DSH_PERMISSION_MODE || '');
add('path', process.env.PATH || '');
add('wayland_display', process.env.WAYLAND_DISPLAY || '');
add('xdg_runtime_dir', process.env.XDG_RUNTIME_DIR || '');
add('wayland_socket_visible', (
  process.env.XDG_RUNTIME_DIR
  && process.env.WAYLAND_DISPLAY
  && fs.existsSync(path.join(process.env.XDG_RUNTIME_DIR, process.env.WAYLAND_DISPLAY))
) ? '1' : '0');
add('api_key_forwarded', process.env.DEEPSEEK_API_KEY === '__API_CANARY__' ? '1' : '0');
add('unrelated_forwarded', Object.prototype.hasOwnProperty.call(process.env, 'UNRELATED_SECRET') ? '1' : '0');
add('allowed_seed_visible', fs.existsSync(path.join(dshHome, 'AGENTS.md')) ? '1' : '0');
add('host_history_in_sandbox_home', fs.existsSync(path.join(dshHome, 'sessions/session-canary.jsonl')) ? '1' : '0');
add('host_dsh_source_visible', fs.existsSync(__HOST_DSH_SOURCE__) ? '1' : '0');
add('host_ssh_visible', fs.existsSync(path.join(process.env.HOME || '', '.ssh/id_test')) ? '1' : '0');
if (__PROBE_RUST__) {
  try {
    add('cargo_version', childProcess.execFileSync('cargo', ['--version'], { encoding: 'utf8' }).trim());
    add('rustc_version', childProcess.execFileSync('rustc', ['--version'], { encoding: 'utf8' }).trim());
  } catch (error) {
    add('cargo_version', 'error');
  }
}
let writable = '0';
try {
  fs.writeFileSync(path.join(dshHome, 'fixture-dsh-ran'), 'ok');
  writable = '1';
} catch (error) {}
add('dsh_home_writable', writable);
for (const argument of process.argv.slice(2)) add('arg', argument);
fs.writeFileSync('report.txt', rows.join('\n') + '\n');
"#;
    let script = script
        .replace("__API_CANARY__", api_canary)
        .replace("__HOST_DSH_SOURCE__", &js_string(&environment.host_dsh))
        .replace("__PROBE_RUST__", if probe_rust { "true" } else { "false" });
    let entrypoint = package.join("lib/bin.js");
    write_executable(&entrypoint, &script);
    symlink(
        "../@deepseek-ai/dsh/lib/bin.js",
        node_modules.join(".bin/dsh"),
    )
    .expect("link fixture dsh");
    node_modules.join(".bin")
}

fn fake_path(fake_bin: &Path, host_path: &OsStr) -> OsString {
    let entries = std::iter::once(fake_bin.to_path_buf()).chain(env::split_paths(host_path));
    env::join_paths(entries).expect("join fake PATH")
}

fn read_report(path: &Path) -> (BTreeMap<String, String>, Vec<String>) {
    let contents = fs::read_to_string(path).expect("read fake DSH report");
    let mut fields = BTreeMap::new();
    let mut arguments = Vec::new();
    for line in contents.lines() {
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if name == "arg" {
            arguments.push(value.to_owned());
        } else {
            fields.insert(name.to_owned(), value.to_owned());
        }
    }
    (fields, arguments)
}

fn find_launch_url(line: &str) -> Option<String> {
    let after_marker = line.split_once("dsh web:")?.1;
    let start = after_marker.find("http://")?;
    after_marker[start..]
        .split_whitespace()
        .next()
        .map(str::to_owned)
}

fn parse_http_url(url: &str) -> Option<(SocketAddr, String)> {
    let rest = url.strip_prefix("http://")?;
    let after_authority = rest.find(['/', '?']);
    let (authority, path) = match after_authority {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().ok()?),
        None => (authority, 80),
    };
    let address = (host, port)
        .to_socket_addrs()
        .ok()?
        .find(|address| address.is_ipv4())?;
    let path = match path {
        "" => "/".to_owned(),
        path if path.starts_with('?') => format!("/{path}"),
        path => path.to_owned(),
    };
    Some((address, path))
}

fn check_web_response(address: SocketAddr, path: &str) -> Result<(), String> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5))
        .map_err(|error| format!("cannot connect to DSH Web: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| format!("cannot set read timeout: {error}"))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .map_err(|error| format!("cannot request DSH Web: {error}"))?;
    let mut buffer = [0u8; 512];
    let read = stream
        .read(&mut buffer)
        .map_err(|error| format!("cannot read DSH Web response: {error}"))?;
    if buffer[..read].starts_with(b"HTTP/") {
        Ok(())
    } else {
        Err("DSH Web did not return an HTTP response".to_owned())
    }
}

fn processes_with_env(name: &str, value: &Path) -> Vec<u32> {
    let mut target = Vec::new();
    target.extend_from_slice(name.as_bytes());
    target.push(b'=');
    target.extend_from_slice(value.as_os_str().as_bytes());

    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let Ok(environ) = fs::read(entry.path().join("environ")) else {
            continue;
        };
        if environ.split(|byte| *byte == 0).any(|item| item == target) {
            found.push(pid);
        }
    }
    found
}

fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

struct RunningChild {
    child: Option<Child>,
}

impl RunningChild {
    fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("child is running")
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        self.stop();
    }
}

#[test]
fn real_dsh_version_and_help_use_a_private_seeded_home() {
    if skip_if_unavailable("real_dsh_version_and_help_use_a_private_seeded_home", true) {
        return;
    }
    let environment = TestEnv::new("real-dsh-version");
    environment.populate_host_fixture();

    let version = environment
        .command(&["dsh", "--version"])
        .output()
        .expect("run DSH version");
    assert!(
        version.status.success(),
        "DSH version failed: {}",
        String::from_utf8_lossy(&version.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&version.stdout).trim().is_empty(),
        "DSH version produced no output"
    );

    let help = environment
        .command(&["dsh", "--help"])
        .output()
        .expect("run DSH help");
    assert!(
        help.status.success(),
        "DSH help failed: {}",
        String::from_utf8_lossy(&help.stderr)
    );
    assert!(
        String::from_utf8_lossy(&help.stdout).contains("Usage:"),
        "DSH help did not contain the launcher usage text"
    );

    let headless_help = environment
        .command(&["dsh", "headless", "--help"])
        .output()
        .expect("run DSH headless help");
    assert!(
        headless_help.status.success(),
        "DSH headless help failed: {}",
        String::from_utf8_lossy(&headless_help.stderr)
    );
    assert!(
        String::from_utf8_lossy(&headless_help.stdout).contains("headless"),
        "DSH headless help did not identify the headless profile"
    );

    let private = environment.private_dsh_home();
    assert!(private.join("AGENTS.md").is_file());
    assert!(!private.join("sessions/session-canary.jsonl").exists());
    assert!(private.parent().unwrap().join("seed-version").is_file());
    assert!(
        environment
            .host_dsh
            .join("sessions/session-canary.jsonl")
            .is_file()
    );
}

#[test]
fn fixture_dsh_sees_private_state_and_only_forwarded_environment() {
    if skip_if_unavailable(
        "fixture_dsh_sees_private_state_and_only_forwarded_environment",
        false,
    ) {
        return;
    }
    let environment = TestEnv::new("fixture-dsh");
    environment.populate_host_fixture();
    let api_canary = "not-a-real-dsh-key";
    let fake_bin = install_fixture_dsh(&environment, api_canary, false);
    let path = fake_path(&fake_bin, &environment.host_path);

    let output = environment
        .command(&["dsh"])
        .env("PATH", path)
        .env("DEEPSEEK_API_KEY", api_canary)
        .env("UNRELATED_SECRET", "must-not-cross-the-boundary")
        .output()
        .expect("run fixture DSH");
    assert!(
        output.status.success(),
        "fixture DSH failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("rustwrap: warning:"),
        "the test environment has no shared Rust toolchain, so a warning was expected"
    );

    let (fields, arguments) = read_report(&environment.workspace.join("report.txt"));
    assert_eq!(
        fields.get("dsh_home").map(String::as_str),
        Some(environment.sandbox_dsh_home().to_string_lossy().as_ref())
    );
    assert_eq!(
        fields.get("permission").map(String::as_str),
        Some("danger-full-access")
    );
    assert_eq!(arguments, ["--profile", "web", "--port", "0", "--no-open"]);
    assert_eq!(
        fields.get("api_key_forwarded").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        fields.get("unrelated_forwarded").map(String::as_str),
        Some("0")
    );
    assert_eq!(
        fields.get("allowed_seed_visible").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        fields
            .get("host_history_in_sandbox_home")
            .map(String::as_str),
        Some("0")
    );
    assert_eq!(
        fields.get("host_dsh_source_visible").map(String::as_str),
        Some("0")
    );
    assert_eq!(
        fields.get("host_ssh_visible").map(String::as_str),
        Some("0")
    );
    assert_eq!(
        fields.get("dsh_home_writable").map(String::as_str),
        Some("1")
    );

    let private = environment.private_dsh_home();
    assert!(private.join("fixture-dsh-ran").is_file());
    assert!(private.join("AGENTS.md").is_file());
    assert!(!private.join("sessions/session-canary.jsonl").exists());
    assert!(!environment.host_dsh.join("fixture-dsh-ran").exists());
    assert!(
        environment
            .host_dsh
            .join("sessions/session-canary.jsonl")
            .is_file()
    );
}

#[test]
fn fixture_dsh_gets_node_dsh_and_rust_on_path() {
    if skip_if_unavailable("fixture_dsh_gets_node_dsh_and_rust_on_path", false) {
        return;
    }
    let Some(host_rust) = host_rust() else {
        eprintln!("skipping fixture_dsh_gets_node_dsh_and_rust_on_path: no Rustup toolchain");
        return;
    };
    let environment = TestEnv::new("fixture-dsh-rust");
    environment.populate_host_fixture();
    let api_canary = "not-a-real-dsh-key";
    let fake_bin = install_fixture_dsh(&environment, api_canary, true);
    let path = fake_path(&fake_bin, &environment.host_path);
    let cargo_home = environment.root.join("cargo-home");
    fs::create_dir_all(&cargo_home).expect("create temporary Cargo home");

    let output = environment
        .command(&["dsh"])
        .env("PATH", &path)
        .env("DEEPSEEK_API_KEY", api_canary)
        .env("CARGO_HOME", &cargo_home)
        .env("RUSTUP_HOME", &host_rust.rustup_home)
        .output()
        .expect("run fixture DSH with Rust");
    assert!(
        output.status.success(),
        "fixture DSH with Rust failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("rustwrap: warning:"),
        "unexpected warning for a complete DSH+Rust environment: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let (fields, arguments) = read_report(&environment.workspace.join("report.txt"));
    assert_eq!(arguments, ["--profile", "web", "--port", "0", "--no-open"]);
    assert!(
        fields
            .get("cargo_version")
            .is_some_and(|version| version.starts_with("cargo ")),
        "cargo was not runnable from the DSH path: {:?}",
        fields.get("cargo_version")
    );
    assert!(
        fields
            .get("rustc_version")
            .is_some_and(|version| version.starts_with("rustc ")),
        "rustc was not runnable from the DSH path: {:?}",
        fields.get("rustc_version")
    );

    let sandbox_path = fields.get("path").expect("fixture DSH should report PATH");
    let entries: Vec<PathBuf> = env::split_paths(OsStr::new(sandbox_path)).collect();
    let node_bin = find_host_tool("node")
        .and_then(|node| node.parent().map(Path::to_path_buf))
        .expect("Node binary directory");
    let cargo_bin = find_host_tool("cargo")
        .and_then(|cargo| cargo.parent().map(Path::to_path_buf))
        .expect("Cargo binary directory");
    assert!(
        entries.contains(&node_bin),
        "Node bin directory missing from DSH PATH: {sandbox_path}"
    );
    assert!(
        entries.contains(&fs::canonicalize(&fake_bin).expect("canonical fixture DSH bin")),
        "DSH bin directory missing from DSH PATH: {sandbox_path}"
    );
    assert!(
        entries.contains(&cargo_bin),
        "Cargo bin directory missing from DSH PATH: {sandbox_path}"
    );
    assert!(
        entries.contains(&PathBuf::from("/usr/bin")),
        "base sandbox PATH missing from DSH PATH: {sandbox_path}"
    );
}

#[test]
fn dsh_receives_graphics_display_environment_and_socket() {
    if skip_if_unavailable(
        "dsh_receives_graphics_display_environment_and_socket",
        false,
    ) {
        return;
    }
    let environment = TestEnv::new("fixture-dsh-graphics");
    environment.populate_host_fixture();
    let api_canary = "not-a-real-dsh-key";
    let fake_bin = install_fixture_dsh(&environment, api_canary, false);
    let path = fake_path(&fake_bin, &environment.host_path);

    let runtime = environment.root.join("runtime");
    fs::create_dir_all(&runtime).expect("create fixture runtime dir");
    let socket = runtime.join("wayland-test");
    let _listener = UnixListener::bind(&socket).expect("bind fixture Wayland socket");

    let output = environment
        .command(&["--graphics", "dsh"])
        .env("PATH", path)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("WAYLAND_DISPLAY", "wayland-test")
        .output()
        .expect("run fixture DSH with graphics");
    assert!(
        output.status.success(),
        "fixture DSH with graphics failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let (fields, arguments) = read_report(&environment.workspace.join("report.txt"));
    assert_eq!(arguments, ["--profile", "web", "--port", "0", "--no-open"]);
    assert_eq!(
        fields.get("wayland_display").map(String::as_str),
        Some("wayland-test")
    );
    assert_eq!(
        fields.get("xdg_runtime_dir").map(String::as_str),
        Some(runtime.to_string_lossy().as_ref())
    );
    assert_eq!(
        fields.get("wayland_socket_visible").map(String::as_str),
        Some("1")
    );
}

#[test]
fn missing_rust_warns_but_still_runs_dsh() {
    if skip_if_unavailable("missing_rust_warns_but_still_runs_dsh", false) {
        return;
    }
    let environment = TestEnv::new("fixture-dsh-no-rust");
    environment.populate_host_fixture();
    let api_canary = "not-a-real-dsh-key";
    let fake_bin = install_fixture_dsh(&environment, api_canary, false);

    let runtime_bin = environment.root.join("runtime-only-bin");
    fs::create_dir_all(&runtime_bin).expect("create restricted runtime bin");
    for (name, source) in [
        (
            "bwrap",
            find_host_tool("bwrap").expect("host bwrap for the test runtime"),
        ),
        (
            "node",
            find_host_tool("node").expect("host Node for the test runtime"),
        ),
        ("dsh", fake_bin.join("dsh")),
    ] {
        symlink(source, runtime_bin.join(name)).expect("link a test runtime tool");
    }

    let output = environment
        .command(&["dsh"])
        .env("PATH", &runtime_bin)
        .output()
        .expect("run fixture DSH without Rust");
    assert!(
        output.status.success(),
        "a missing Rust toolchain must not stop DSH: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostic.contains("rustwrap: warning:") && diagnostic.contains("Rust is unavailable"),
        "missing Rust did not produce the expected warning: {diagnostic}"
    );
    assert!(
        environment.workspace.join("report.txt").is_file(),
        "the DSH process did not run"
    );
}

#[test]
fn real_dsh_web_starts_is_reachable_and_cleans_up() {
    if skip_if_unavailable("real_dsh_web_starts_is_reachable_and_cleans_up", true) {
        return;
    }
    let environment = TestEnv::new("real-dsh-web");
    environment.populate_host_fixture();
    let mut command = environment.command(&["dsh"]);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("start DSH Web");
    let stdout = child.stdout.take().expect("DSH Web stdout");
    let stderr = child.stderr.take().expect("DSH Web stderr");
    let (lines_tx, lines_rx) = mpsc::channel();
    let stdout_thread = thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if lines_tx.send(line).is_err() {
                break;
            }
        }
    });
    let stderr_thread = thread::spawn(move || {
        let mut sink = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut sink);
    });
    let mut running = RunningChild { child: Some(child) };

    let deadline = Instant::now() + Duration::from_secs(90);
    let mut launch_url = None;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match lines_rx.recv_timeout(remaining) {
            Ok(line) => {
                if let Some(url) = find_launch_url(&line) {
                    launch_url = Some(url);
                    break;
                }
            }
            Err(_) => break,
        }
    }

    let launch_url = match launch_url {
        Some(url) => url,
        None => {
            let status = running.child_mut().try_wait().ok().flatten();
            running.stop();
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            panic!("DSH Web did not print a launch URL (status: {status:?})");
        }
    };
    let (address, path) = parse_http_url(&launch_url).expect("parse DSH Web launch URL");
    assert!(
        address.ip().is_loopback(),
        "DSH Web must be on host loopback"
    );
    check_web_response(address, &path).expect("DSH Web must answer on host loopback");

    running.stop();
    let _ = stdout_thread.join();
    let _ = stderr_thread.join();

    assert!(
        wait_until(Duration::from_secs(5), || {
            processes_with_env("DSH_HOME", &environment.sandbox_dsh_home()).is_empty()
        }),
        "a sandbox process remained after the wrapper was terminated"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            TcpStream::connect_timeout(&address, Duration::from_millis(150)).is_err()
        }),
        "the DSH Web listener remained open after the sandbox was terminated"
    );

    let private = environment.private_dsh_home();
    assert!(private.join("profiles/web/package.json").is_file());
    assert!(private.join(".credentials.yaml").is_file());
    assert!(!private.join("sessions/session-canary.jsonl").exists());
    assert!(
        environment
            .host_dsh
            .join("sessions/session-canary.jsonl")
            .is_file()
    );
}
