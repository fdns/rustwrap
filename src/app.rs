use crate::agent;
use crate::cli::{self, Parsed, RunCommand, Task};
use crate::doctor;
use crate::error::Error;
use crate::host;
use crate::host::paths::compose_sandbox_path;
use crate::launch;
use crate::sandbox::{BackendRegistry, PreparedLaunch};
use crate::session::{self, BindMount, HostEnvironment, IpcPolicy, Session, SessionContext};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

/// Run rustwrap from process arguments.
///
/// Help and version requests return 0. Doctor returns its read-only readiness
/// status. A command invocation replaces the current process using the
/// selected backend's prepared launch.
pub fn run<I>(args: I) -> Result<u8, Error>
where
    I: IntoIterator<Item = OsString>,
{
    match cli::parse(args)? {
        Parsed::Help => {
            print!("{}", cli::HELP);
            Ok(0)
        }
        Parsed::Version => {
            println!("rustwrap {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Parsed::Doctor(doctor_command) => {
            let host = HostEnvironment::from_process();
            let cwd = std::env::current_dir().map_err(|error| {
                Error::refused(format!("cannot determine the current directory: {error}"))
            })?;
            let registry = BackendRegistry::builtin();
            let backend = registry
                .find(&doctor_command.sandbox)
                .ok_or_else(|| unknown_backend_error(&doctor_command.sandbox, &registry))?;
            let report = doctor::diagnose(backend, &host, &cwd, session::current_euid());
            print!("{}", report.render());
            Ok(report.exit_code())
        }
        Parsed::Run(run) => {
            let host = HostEnvironment::from_process();
            let cwd = std::env::current_dir().map_err(|error| {
                Error::refused(format!("cannot determine the current directory: {error}"))
            })?;
            let registry = BackendRegistry::builtin();
            let prepared =
                prepare_run_with_warnings(&run, &host, &cwd, session::current_euid(), &registry)?;
            for warning in &prepared.warnings {
                eprintln!("rustwrap: warning: {warning}");
            }
            launch::exec(prepared.launch)?;
            Ok(0)
        }
    }
}

struct PreparedRun {
    launch: PreparedLaunch,
    warnings: Vec<String>,
}

struct GraphicsSession {
    environment: BTreeMap<String, OsString>,
    mounts: Vec<BindMount>,
    ipc_policy: IpcPolicy,
}

/// Select a backend, build the session, and prepare the launch without
/// executing it. This is the orchestration seam used by tests. The production
/// path collects warnings and prints them before replacing the process.
pub fn prepare_run(
    run: &RunCommand,
    host: &HostEnvironment,
    cwd: &Path,
    euid: u32,
    registry: &BackendRegistry,
) -> Result<PreparedLaunch, Error> {
    prepare_run_with_warnings(run, host, cwd, euid, registry).map(|prepared| prepared.launch)
}

fn prepare_run_with_warnings(
    run: &RunCommand,
    host: &HostEnvironment,
    cwd: &Path,
    euid: u32,
    registry: &BackendRegistry,
) -> Result<PreparedRun, Error> {
    let backend = registry
        .find(&run.sandbox)
        .ok_or_else(|| unknown_backend_error(&run.sandbox, registry))?;
    let mut warnings = Vec::new();
    let session = match &run.task {
        Task::Exec { command } => {
            prepare_exec(command, run.graphics, host, cwd, euid, &mut warnings)?
        }
        Task::Dsh { args } => prepare_dsh(args, run.graphics, host, cwd, euid, &mut warnings)?,
    };
    let launch = backend.prepare(&session)?;
    Ok(PreparedRun { launch, warnings })
}

fn prepare_exec(
    command: &[OsString],
    graphics_requested: bool,
    host: &HostEnvironment,
    cwd: &Path,
    euid: u32,
    warnings: &mut Vec<String>,
) -> Result<Session, Error> {
    let context = SessionContext::prepare(cwd, host, euid)?;
    let GraphicsSession {
        environment: graphics_environment,
        mounts: graphics_mounts,
        ipc_policy,
    } = request_graphics(graphics_requested, host, &context, warnings)?;
    let rust = host::rust::provision(host, &context);
    let (mut environment, path_entries, mounts, rust_warnings) = rust.into_parts();
    warnings.extend(rust_warnings);

    let base_path = context
        .environment()
        .get("PATH")
        .cloned()
        .unwrap_or_default();
    let path = compose_sandbox_path(&base_path, &path_entries)?;
    environment.insert("PATH".to_owned(), path);
    environment.extend(graphics_environment);

    let mut mounts = mounts;
    mounts.extend(graphics_mounts);

    context.into_session_with_ipc(command.to_vec(), environment, mounts, ipc_policy)
}

fn prepare_dsh(
    args: &[OsString],
    graphics_requested: bool,
    host: &HostEnvironment,
    cwd: &Path,
    euid: u32,
    warnings: &mut Vec<String>,
) -> Result<Session, Error> {
    let context = SessionContext::prepare(cwd, host, euid)?;
    let plan = agent::dsh::plan(args, &context, host);
    let (dsh_args, plan_environment, state_home) = plan.into_parts();
    let GraphicsSession {
        environment: graphics_environment,
        mounts: graphics_mounts,
        ipc_policy,
    } = request_graphics(graphics_requested, host, &context, warnings)?;

    let runtime = host::dsh::resolve_runtime(host, &context)?;
    let (mut command, runtime_environment, mut mounts, dsh_path_entries) = runtime.into_parts();
    let state = host::state::prepare_dsh_state(host, &context, &state_home)?;
    mounts.push(state.into_mount());

    let rust = host::rust::provision(host, &context);
    let (rust_environment, rust_path_entries, rust_mounts, rust_warnings) = rust.into_parts();
    warnings.extend(rust_warnings);
    for mount in rust_mounts {
        if mounts
            .iter()
            .any(|existing| existing.target() == mount.target())
        {
            warnings.push(format!(
                "skipping Rust mount at '{}' because that target is already used by the session",
                mount.target().display()
            ));
        } else {
            mounts.push(mount);
        }
    }

    command.extend(dsh_args);
    let mut environment = plan_environment;
    environment.extend(runtime_environment);
    environment.extend(rust_environment);
    environment.extend(graphics_environment);

    let base_path = context
        .environment()
        .get("PATH")
        .cloned()
        .unwrap_or_default();
    let mut path_additions = dsh_path_entries;
    path_additions.extend(rust_path_entries);
    let path = compose_sandbox_path(&base_path, &path_additions)?;
    environment.insert("PATH".to_owned(), path);

    mounts.extend(graphics_mounts);
    context.into_session_with_ipc(command, environment, mounts, ipc_policy)
}

fn request_graphics(
    requested: bool,
    host: &HostEnvironment,
    context: &SessionContext,
    warnings: &mut Vec<String>,
) -> Result<GraphicsSession, Error> {
    if !requested {
        return Ok(GraphicsSession {
            environment: BTreeMap::new(),
            mounts: Vec::new(),
            ipc_policy: IpcPolicy::Private,
        });
    }
    let (environment, mounts, ipc_policy, graphics_warnings) =
        host::graphics::provision(host, context)?.into_parts();
    warnings.extend(graphics_warnings);
    Ok(GraphicsSession {
        environment,
        mounts,
        ipc_policy,
    })
}

fn unknown_backend_error(name: &str, registry: &BackendRegistry) -> Error {
    let available = registry.names();
    let available = if available.is_empty() {
        "none".to_owned()
    } else {
        available.join(", ")
    };
    Error::usage(format!(
        "unknown sandbox backend '{name}' (available: {available})"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{BackendProbe, SandboxBackend};
    use crate::test_support::{TestDir, host_environment};
    use std::cell::RefCell;
    use std::process::Command;
    use std::rc::Rc;

    #[derive(Clone)]
    struct RecordingBackend {
        name: &'static str,
        sessions: Rc<RefCell<Vec<Session>>>,
    }

    impl SandboxBackend for RecordingBackend {
        fn name(&self) -> &str {
            self.name
        }

        fn probe(&self, _workspace: &Path) -> Result<BackendProbe, Error> {
            Ok(BackendProbe::ready("recording backend is ready"))
        }

        fn prepare(&self, session: &Session) -> Result<PreparedLaunch, Error> {
            self.sessions.borrow_mut().push(session.clone());
            let mut command = Command::new("recording-backend");
            command.args(session.command());
            Ok(PreparedLaunch::new(command))
        }
    }

    fn parsed(args: &[&str]) -> Parsed {
        cli::parse(args.iter().map(OsString::from)).expect("arguments should parse")
    }

    #[test]
    fn orchestration_uses_the_selected_backend_and_prepared_command() {
        let directory = TestDir::new("app-orchestration");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let sessions = Rc::new(RefCell::new(Vec::new()));
        let backend = RecordingBackend {
            name: "bwrap",
            sessions: Rc::clone(&sessions),
        };
        let registry = BackendRegistry::new(vec![Box::new(backend)]);
        let Parsed::Run(run) = parsed(&["rustwrap", "exec", "--", "printf", "%s", "hello world"])
        else {
            panic!("expected a run invocation");
        };

        let prepared = prepare_run(&run, &host_environment(&home), &workspace, 1000, &registry)
            .expect("orchestration should succeed");

        let recorded = sessions.borrow();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].command(),
            ["printf", "%s", "hello world"].map(OsString::from)
        );
        assert_eq!(
            recorded[0].environment().get("PATH").unwrap(),
            session::SANDBOX_PATH
        );
        assert_eq!(prepared.command().get_program(), "recording-backend");
        assert_eq!(
            prepared
                .command()
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["printf", "%s", "hello world"]
        );
    }

    #[test]
    fn orchestration_selects_backends_by_name() {
        let directory = TestDir::new("app-backend-selection");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let first = Rc::new(RefCell::new(Vec::new()));
        let second = Rc::new(RefCell::new(Vec::new()));
        let registry = BackendRegistry::new(vec![
            Box::new(RecordingBackend {
                name: "bwrap",
                sessions: Rc::clone(&first),
            }),
            Box::new(RecordingBackend {
                name: "other",
                sessions: Rc::clone(&second),
            }),
        ]);
        let Parsed::Run(run) = parsed(&["rustwrap", "--sandbox", "other", "exec", "true"]) else {
            panic!("expected a run invocation");
        };

        prepare_run(&run, &host_environment(&home), &workspace, 1000, &registry)
            .expect("selected backend should prepare");
        assert!(first.borrow().is_empty());
        assert_eq!(second.borrow().len(), 1);
    }

    #[test]
    fn unknown_backend_is_rejected_before_the_backend_runs() {
        let directory = TestDir::new("app-unknown-backend");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let sessions = Rc::new(RefCell::new(Vec::new()));
        let registry = BackendRegistry::new(vec![Box::new(RecordingBackend {
            name: "bwrap",
            sessions: Rc::clone(&sessions),
        })]);
        let Parsed::Run(run) = parsed(&[
            "rustwrap",
            "--sandbox",
            "docker",
            "exec",
            "sh",
            "-c",
            "exit 99",
        ]) else {
            panic!("expected a run invocation");
        };

        let error = prepare_run(&run, &host_environment(&home), &workspace, 1000, &registry)
            .expect_err("unknown backend should be rejected");
        assert!(error.is_usage());
        assert!(
            error
                .to_string()
                .contains("unknown sandbox backend 'docker'")
        );
        assert!(sessions.borrow().is_empty());
    }

    #[test]
    fn a_guard_failure_never_reaches_the_backend() {
        let directory = TestDir::new("app-guard");
        let home = directory.dir("home");
        let sessions = Rc::new(RefCell::new(Vec::new()));
        let registry = BackendRegistry::new(vec![Box::new(RecordingBackend {
            name: "bwrap",
            sessions: Rc::clone(&sessions),
        })]);
        let Parsed::Run(run) = parsed(&["rustwrap", "exec", "true"]) else {
            panic!("expected a run invocation");
        };

        let error = prepare_run(&run, &host_environment(&home), &home, 1000, &registry)
            .expect_err("using HOME as the workspace should fail");
        assert!(error.to_string().contains("home directory"));
        assert!(sessions.borrow().is_empty());
    }

    #[test]
    fn missing_rust_warning_is_reported_without_changing_the_exec_path() {
        let directory = TestDir::new("app-rust-warning");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let sessions = Rc::new(RefCell::new(Vec::new()));
        let registry = BackendRegistry::new(vec![Box::new(RecordingBackend {
            name: "bwrap",
            sessions: Rc::clone(&sessions),
        })]);
        let Parsed::Run(run) = parsed(&["rustwrap", "exec", "true"]) else {
            panic!("expected a run invocation");
        };

        let prepared =
            prepare_run_with_warnings(&run, &host_environment(&home), &workspace, 1000, &registry)
                .expect("a missing Rust runtime must not stop the launch");

        assert!(
            prepared
                .warnings
                .iter()
                .any(|warning| warning.contains("Rust is unavailable")),
            "missing Rust warning was not collected: {:?}",
            prepared.warnings
        );
        let sessions = sessions.borrow();
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].environment().get("PATH").unwrap(),
            session::SANDBOX_PATH
        );
        assert!(!sessions[0].environment().contains_key("CARGO_HOME"));
    }
}
