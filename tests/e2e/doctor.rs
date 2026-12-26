use crate::utils::{
    TestRoot, host_executable, require_bwrap, rustwrap_command, write_executable, write_file,
};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct DoctorEnv {
    _root: TestRoot,
    home: PathBuf,
    workspace: PathBuf,
    path: OsString,
    state: PathBuf,
    node_log: PathBuf,
}

#[derive(Clone, Copy)]
enum DshFixture {
    Missing,
    Path,
    NpxCache,
}

impl DoctorEnv {
    fn new(label: &str, with_dsh: bool) -> Option<Self> {
        Self::build(
            label,
            if with_dsh {
                DshFixture::Path
            } else {
                DshFixture::Missing
            },
        )
    }

    fn new_with_npx_cache(label: &str) -> Option<Self> {
        Self::build(label, DshFixture::NpxCache)
    }

    fn build(label: &str, dsh: DshFixture) -> Option<Self> {
        let root = TestRoot::new(label);
        let home = root.dir("home");
        let workspace = root.dir("workspace");
        let bwrap_bin = root.dir("bwrap-bin");
        let bwrap = host_executable("bwrap")?;
        symlink(&bwrap, bwrap_bin.join("bwrap")).expect("link host bwrap into test PATH");

        let mut path_entries = Vec::new();
        if !matches!(dsh, DshFixture::Missing) {
            path_entries.push(install_fixture_node(&root));
        }
        match dsh {
            DshFixture::Missing => {}
            DshFixture::Path => {
                path_entries.push(install_fixture_dsh(&root.path().join("install")));
            }
            DshFixture::NpxCache => {
                install_fixture_dsh(&home.join(".npm/_npx/fixture"));
            }
        }
        path_entries.push(bwrap_bin);

        Some(Self {
            home,
            workspace,
            path: std::env::join_paths(path_entries).expect("join test PATH"),
            state: root.path().join("state"),
            node_log: root.path().join("node-calls.log"),
            _root: root,
        })
    }

    fn command(&self) -> Command {
        let mut command = rustwrap_command(
            &self.home,
            &self.workspace,
            self.path.as_os_str(),
            &["doctor"],
        );
        command.env("XDG_STATE_HOME", &self.state);
        command.env("RUSTWRAP_TEST_NODE_LOG", &self.node_log);
        command
    }

    fn run(&self) -> Output {
        self.command().output().expect("run rustwrap doctor")
    }
}

fn install_fixture_node(root: &TestRoot) -> PathBuf {
    let node_bin = root.dir("node/bin");
    fs::create_dir_all(root.path().join("node/lib/node_modules")).expect("node lib dir");
    write_executable(
        &node_bin.join("node"),
        "#!/bin/sh\n\
         if [ -n \"${RUSTWRAP_TEST_NODE_LOG:-}\" ]; then\n\
         \tprintf '%s\\n' \"$*\" >> \"$RUSTWRAP_TEST_NODE_LOG\"\n\
         fi\n\
         if [ \"${1:-}\" = \"--version\" ]; then\n\
         \tprintf 'v27.0.0\\n'\n\
         \texit 0\n\
         fi\n\
         exit 97\n",
    );
    node_bin
}

fn install_fixture_dsh(install_root: &Path) -> PathBuf {
    write_file(
        install_root,
        "node_modules/@deepseek-ai/dsh/package.json",
        "{\"name\":\"@deepseek-ai/dsh\",\"engines\":{\"node\":\">=26.13.1\"}}\n",
        0o644,
    );
    let package = install_root.join("node_modules/@deepseek-ai/dsh");
    let lib = package.join("lib");
    fs::create_dir_all(&lib).expect("DSH lib dir");
    write_executable(
        &lib.join("bin.js"),
        "#!/bin/sh\n# The doctor test must never execute this entrypoint.\nexit 99\n",
    );
    let dsh_bin = install_root.join("node_modules/.bin");
    fs::create_dir_all(&dsh_bin).expect("DSH bin dir");
    symlink("../@deepseek-ai/dsh/lib/bin.js", dsh_bin.join("dsh")).expect("link fixture dsh");
    dsh_bin
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn doctor_reports_missing_dsh_and_keeps_required_semantics() {
    if !require_bwrap("doctor_reports_missing_dsh_and_keeps_required_semantics") {
        return;
    }
    let Some(environment) = DoctorEnv::new("doctor-missing-dsh", false) else {
        eprintln!("skipping doctor_reports_missing_dsh_and_keeps_required_semantics: no bwrap");
        return;
    };

    let output = environment.run();
    let report = stdout(&output);
    let diagnostic = stderr(&output);

    assert_eq!(
        output.status.code(),
        Some(1),
        "doctor should report a required-check failure\nstdout:\n{report}\nstderr:\n{diagnostic}"
    );
    assert!(report.contains("Sandbox backend (bwrap)"), "{report}");
    assert!(report.contains("Workspace"), "{report}");
    assert!(report.contains("[ok] Workspace:"), "{report}");
    assert!(report.contains("DSH"), "{report}");
    assert!(report.contains("cannot find 'node'"), "{report}");
    assert!(report.contains("DSH private state"), "{report}");
    assert!(
        report.contains("Result: required checks failed."),
        "{report}"
    );
    assert!(
        !environment.state.exists(),
        "doctor must not create or seed private DSH state"
    );
    assert!(
        !environment.home.join(".dsh").exists(),
        "doctor must not create a host DSH home"
    );
}

#[test]
fn doctor_passes_with_fixture_dsh_without_launching_it_or_writing_state() {
    if !require_bwrap("doctor_passes_with_fixture_dsh_without_launching_it_or_writing_state") {
        return;
    }
    let Some(environment) = DoctorEnv::new("doctor-fixture-dsh", true) else {
        eprintln!(
            "skipping doctor_passes_with_fixture_dsh_without_launching_it_or_writing_state: \
             no bwrap"
        );
        return;
    };
    write_file(
        &environment.home,
        ".dsh/.credentials.yaml",
        "version: 1\n# doctor-must-not-seed\n",
        0o600,
    );

    let output = environment.run();
    let report = stdout(&output);
    let diagnostic = stderr(&output);

    assert_eq!(
        output.status.code(),
        Some(0),
        "doctor should pass with fixture DSH/Node\nstdout:\n{report}\nstderr:\n{diagnostic}"
    );
    assert!(report.contains("Sandbox backend (bwrap)"), "{report}");
    assert!(report.contains("[ok] Workspace:"), "{report}");
    assert!(report.contains("[ok] Node:"), "{report}");
    assert!(report.contains("[ok] DSH entrypoint:"), "{report}");
    assert!(report.contains("Node/DSH compatibility"), "{report}");
    assert!(report.contains("DSH private state"), "{report}");
    assert!(
        report.contains("Rust runtime unavailable (optional)"),
        "optional Rust absence must be reported as a warning, not a failure: {report}"
    );
    assert!(
        report.contains("Result: required checks passed."),
        "{report}"
    );
    assert!(
        !environment.state.exists(),
        "doctor must not create or seed private DSH state"
    );
    assert_eq!(
        fs::read_to_string(environment.home.join(".dsh/.credentials.yaml"))
            .expect("host DSH credential fixture remains")
            .lines()
            .collect::<Vec<_>>(),
        ["version: 1", "# doctor-must-not-seed"]
    );

    let calls = fs::read_to_string(&environment.node_log).expect("fake node was invoked");
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        ["--version"],
        "doctor may query Node's version but must not launch DSH"
    );
}

#[test]
fn doctor_uses_an_npx_cached_dsh_read_only() {
    if !require_bwrap("doctor_uses_an_npx_cached_dsh_read_only") {
        return;
    }
    let Some(environment) = DoctorEnv::new_with_npx_cache("doctor-npx-dsh") else {
        eprintln!("skipping doctor_uses_an_npx_cached_dsh_read_only: no bwrap");
        return;
    };

    let output = environment.run();
    let report = stdout(&output);
    let diagnostic = stderr(&output);

    assert_eq!(
        output.status.code(),
        Some(0),
        "doctor should pass with an npx-cached DSH\nstdout:\n{report}\nstderr:\n{diagnostic}"
    );
    assert!(
        report.contains("[ok] DSH entrypoint:") && report.contains("(from npm npx cache)"),
        "{report}"
    );
    assert!(
        report.contains("Result: required checks passed."),
        "{report}"
    );
    assert!(
        !environment.state.exists(),
        "doctor must not create or seed private DSH state"
    );
    assert!(
        !environment.home.join(".dsh").exists(),
        "doctor must not create a host DSH home"
    );
    let calls = fs::read_to_string(&environment.node_log).expect("fake node was invoked");
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        ["--version"],
        "doctor must not execute the npx-cached DSH entrypoint"
    );
}
