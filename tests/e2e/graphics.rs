use crate::utils::{MINIMAL_HOST_PATH, TestRoot, require_bwrap, rustwrap_command};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct TestEnv {
    _root: TestRoot,
    home: PathBuf,
    workspace: PathBuf,
    runtime: PathBuf,
    socket: PathBuf,
    _listener: UnixListener,
}

impl TestEnv {
    fn new(label: &str) -> Self {
        let root = TestRoot::new(label);
        let home = root.dir("home");
        let workspace = root.dir("workspace");
        let runtime = root.dir("runtime");
        let socket = runtime.join("wayland-test");
        let listener = UnixListener::bind(&socket).expect("bind fixture Wayland socket");
        fs::write(runtime.join("canary"), "host runtime content").expect("write canary");
        let _bus_listener =
            UnixListener::bind(runtime.join("bus")).expect("bind a non-display runtime socket");
        Self {
            _root: root,
            home,
            workspace,
            runtime,
            socket,
            _listener: listener,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = rustwrap_command(
            &self.home,
            &self.workspace,
            OsStr::new(MINIMAL_HOST_PATH),
            args,
        );
        command.env("XDG_RUNTIME_DIR", &self.runtime);
        command.env("WAYLAND_DISPLAY", "wayland-test");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run rustwrap")
    }

    fn path<'a>(&self, path: &'a Path) -> &'a str {
        path.to_str().expect("test path must be UTF-8")
    }
}

#[test]
fn wayland_socket_is_exposed_with_the_flag_and_keeps_ipc_private() {
    if !require_bwrap("wayland_socket_is_exposed_with_the_flag_and_keeps_ipc_private") {
        return;
    }
    let environment = TestEnv::new("wayland");
    let script = r#"
set -eu
test -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"
test "$WAYLAND_DISPLAY" = "wayland-test"
test "$XDG_RUNTIME_DIR" = "$1"
test ! -e "$XDG_RUNTIME_DIR/canary"
test ! -e "$XDG_RUNTIME_DIR/bus"
test -z "${DISPLAY:-}"
readlink /proc/self/ns/ipc
"#;
    let output = environment.run(&[
        "--graphics",
        "exec",
        "--",
        "sh",
        "-c",
        script,
        "sh",
        environment.path(&environment.runtime),
    ]);
    assert!(
        output.status.success(),
        "graphics launch failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let inside = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let outside = fs::read_link("/proc/self/ns/ipc")
        .expect("read host IPC namespace")
        .to_string_lossy()
        .into_owned();
    assert_ne!(
        inside, outside,
        "a Wayland-only session must keep the IPC namespace private"
    );
    assert!(environment.socket.exists(), "fixture socket should remain");
}

#[test]
fn wayland_display_and_socket_are_not_exposed_without_the_flag() {
    if !require_bwrap("wayland_display_and_socket_are_not_exposed_without_the_flag") {
        return;
    }
    let environment = TestEnv::new("no-graphics");
    let script = r#"
set -eu
test ! -S "$1"
test -z "${WAYLAND_DISPLAY:-}"
test -z "${XDG_RUNTIME_DIR:-}"
test -z "${DISPLAY:-}"
"#;
    let output = environment.run(&[
        "exec",
        "--",
        "sh",
        "-c",
        script,
        "sh",
        environment.path(&environment.socket),
    ]);
    assert!(
        output.status.success(),
        "non-graphics launch failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn wayland_display_pointing_at_docker_socket_is_not_exposed() {
    if !require_bwrap("wayland_display_pointing_at_docker_socket_is_not_exposed") {
        return;
    }
    let environment = TestEnv::new("docker-socket");
    let docker_socket = environment.runtime.join("docker.sock");
    let _docker_listener =
        UnixListener::bind(&docker_socket).expect("bind unrelated runtime socket");
    let marker = environment.workspace.join("launched");
    let script = r#"
set -eu
test ! -S "$1"
test -z "${WAYLAND_DISPLAY:-}"
test -z "${XDG_RUNTIME_DIR:-}"
printf launched > "$2"
"#;
    let output = environment
        .command(&[
            "--graphics",
            "exec",
            "--",
            "sh",
            "-c",
            script,
            "sh",
            environment.path(&docker_socket),
            environment.path(&marker),
        ])
        .env("WAYLAND_DISPLAY", "docker.sock")
        .output()
        .expect("run rustwrap with a non-display WAYLAND_DISPLAY");

    if output.status.success() {
        // A host with real GPU nodes may still launch a GPU-only session;
        // the unrelated socket and its environment must remain absent.
        assert!(
            marker.is_file(),
            "the command did not run despite reporting success"
        );
    } else {
        assert!(
            !marker.exists(),
            "the command ran even though the non-display socket could not be exposed"
        );
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(
            diagnostic.contains("cannot expose host graphics"),
            "unexpected failure for a rejected WAYLAND_DISPLAY: {diagnostic}"
        );
    }
}
