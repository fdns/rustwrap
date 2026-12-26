use crate::error::Error;
use crate::sandbox::{BackendProbe, PreparedLaunch, SandboxBackend};
use crate::session::{
    BindMount, IpcPolicy, MountAccess, MountKind, SANDBOX_RESERVED_ROOTS, Session,
    is_display_socket_path, is_graphics_device_target,
};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const BWRAP: &str = "bwrap";
const MERGED_ROOTS: &[&str] = &["/bin", "/sbin", "/lib", "/lib64"];

// The only /etc material copied into the synthetic root. These files are what
// the dynamic loader, NSS/DNS, and a minimal shell need. Private key
// directories and unrelated configuration are intentionally absent.
const REQUIRED_ETC_FILES: &[&str] = &[
    "etc/ld.so.cache",
    "etc/passwd",
    "etc/group",
    "etc/nsswitch.conf",
    "etc/hosts",
    "etc/resolv.conf",
];

const OPTIONAL_ETC_PATHS: &[&str] = &[
    "etc/gai.conf",
    "etc/host.conf",
    "etc/services",
    "etc/protocols",
    "etc/rpc",
    "etc/ld.so.conf",
    "etc/ld.so.conf.d",
    "etc/alternatives",
    "etc/localtime",
    "etc/terminfo",
    "etc/ssl/certs",
    "etc/ssl/cert.pem",
    "etc/ssl/openssl.cnf",
    "etc/ca-certificates",
    "etc/pki/ca-trust",
    "etc/pki/tls/certs",
    "etc/pki/tls/cert.pem",
    "etc/fonts",
    "etc/drirc",
    "etc/vulkan",
    "etc/X11",
];

/// Bubblewrap implementation of the sandbox backend.
#[derive(Debug, Default)]
pub struct BubblewrapBackend {
    program: Option<PathBuf>,
}

impl BubblewrapBackend {
    pub fn new() -> Self {
        Self { program: None }
    }

    #[cfg(test)]
    fn with_program(program: impl Into<PathBuf>) -> Self {
        Self {
            program: Some(program.into()),
        }
    }

    fn resolve_program(&self, workspace: &Path) -> Result<PathBuf, Error> {
        if let Some(program) = &self.program {
            return Ok(program.clone());
        }
        let path = env::var_os("PATH");
        resolve_bwrap(path.as_deref(), workspace)
    }
}

impl SandboxBackend for BubblewrapBackend {
    fn name(&self) -> &str {
        "bwrap"
    }

    fn probe(&self, workspace: &Path) -> Result<BackendProbe, Error> {
        let program = self.resolve_program(workspace)?;
        let mut command = Command::new(&program);
        add_isolation_flags(&mut command, true);
        command
            .arg("--ro-bind")
            .arg("/")
            .arg("/")
            .arg("--")
            .arg("/bin/true");
        // The probe must not inherit host secrets. It executes only the
        // trusted host no-op above, not project or agent code.
        command.env_clear();
        command.env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        );
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let output = command.output().map_err(|error| {
            Error::backend(format!(
                "cannot execute Bubblewrap at '{}': {error}; check that it is a working executable",
                program.display()
            ))
        })?;
        if output.status.success() {
            return Ok(BackendProbe::ready(format!(
                "Bubblewrap at '{}' can create the namespaces used by rustwrap",
                program.display()
            )));
        }

        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        let mut message = format!(
            "Bubblewrap at '{}' could not start with the required namespaces ({})",
            program.display(),
            output.status
        );
        if !detail.is_empty() {
            message.push_str("; bwrap said: ");
            message.push_str(detail);
        }
        message.push_str(
            "; check that unprivileged user namespaces are enabled and allowed by host policy",
        );
        Err(Error::backend(message))
    }

    fn prepare(&self, session: &Session) -> Result<PreparedLaunch, Error> {
        let program = self.resolve_program(session.workspace())?;
        let mut command = Command::new(program);

        add_isolation_flags(&mut command, session.ipc_policy() == IpcPolicy::Private);

        add_root_mounts(&mut command)?;

        // /tmp is created before HOME so that a home below /tmp can be mounted
        // inside it. HOME is created before the workspace so a workspace below
        // HOME can be mounted inside the synthetic home.
        command.arg("--proc").arg("/proc");
        command.arg("--dev").arg("/dev");
        command.arg("--tmpfs").arg("/tmp");
        command.arg("--tmpfs").arg(session.home());
        command.arg("--chmod").arg("0700").arg(session.home());
        add_extra_mounts(&mut command, session)?;
        command
            .arg("--bind")
            .arg(session.workspace())
            .arg(session.workspace());
        command.arg("--chdir").arg(session.workspace());

        // Pass the allowlisted environment through Bubblewrap's own process
        // environment instead of argv, so secrets never appear in process
        // listings. Bubblewrap passes this environment through to the child.
        command.env_clear();
        for (name, value) in session.environment() {
            command.env(name, value);
        }

        command.arg("--");
        command.args(session.command());

        Ok(PreparedLaunch::new(command))
    }
}

fn add_isolation_flags(command: &mut Command, ipc_private: bool) {
    command.args([
        "--unshare-user",
        "--unshare-pid",
        "--unshare-uts",
        "--unshare-cgroup-try",
        "--die-with-parent",
    ]);
    if ipc_private {
        command.arg("--unshare-ipc");
    }
}

fn add_extra_mounts(command: &mut Command, session: &Session) -> Result<(), Error> {
    let mut mounts = session.mounts().to_vec();
    mounts.sort_by(|left, right| {
        left.target()
            .components()
            .count()
            .cmp(&right.target().components().count())
            .then_with(|| left.target().cmp(right.target()))
    });

    for mount in mounts {
        validate_extra_mount_target(&mount, session)?;
        let flag = match mount.kind() {
            MountKind::Path => match mount.access() {
                MountAccess::ReadOnly => "--ro-bind",
                MountAccess::ReadWrite => "--bind",
            },
            MountKind::Device => "--dev-bind",
            MountKind::Socket | MountKind::KernelFs => "--ro-bind",
        };
        command.arg(flag).arg(mount.source()).arg(mount.target());
    }
    Ok(())
}

fn validate_extra_mount_target(mount: &BindMount, session: &Session) -> Result<(), Error> {
    let target = mount.target();
    match mount.kind() {
        MountKind::Device => {
            if is_graphics_device_target(target) {
                return validate_not_home_or_workspace(mount, session);
            }
            return Err(Error::backend(format!(
                "device mount target '{}' is not an approved GPU device node",
                target.display()
            )));
        }
        MountKind::KernelFs => {
            if target == Path::new("/sys") && mount.source() == Path::new("/sys") {
                return validate_not_home_or_workspace(mount, session);
            }
            return Err(Error::backend(format!(
                "kernel filesystem mount must expose only '/sys' to '/sys' (got '{}' -> '{}')",
                mount.source().display(),
                target.display(),
            )));
        }
        MountKind::Socket => {
            if !is_display_socket_path(mount.source()) || !is_display_socket_path(target) {
                return Err(Error::backend(format!(
                    "socket mount '{}' -> '{}' is not an X11 or Wayland display socket path",
                    mount.source().display(),
                    target.display()
                )));
            }
            if mount.source() != target {
                return Err(Error::backend(format!(
                    "display socket must be exposed at its original path (source '{}', target \
                     '{}')",
                    mount.source().display(),
                    target.display(),
                )));
            }
        }
        MountKind::Path => {}
    }
    // /tmp is a private tmpfs created before extra mounts. Bind mounts just
    // below it are intentional, but replacing /tmp itself would expose a host
    // directory as the sandbox temp directory.
    if target == Path::new("/tmp") {
        return Err(Error::backend(
            "extra mount target '/tmp' would replace the private sandbox /tmp",
        ));
    }
    for root in SANDBOX_RESERVED_ROOTS {
        let root = Path::new(root);
        if target == root || target.starts_with(root) {
            return Err(Error::backend(format!(
                "extra mount target '{}' collides with the Bubblewrap-managed path '{}'",
                target.display(),
                root.display()
            )));
        }
    }
    validate_not_home_or_workspace(mount, session)
}

fn validate_not_home_or_workspace(mount: &BindMount, session: &Session) -> Result<(), Error> {
    let target = mount.target();
    if target == session.home()
        || session.home().starts_with(target)
        || target.starts_with(session.workspace())
        || session.workspace().starts_with(target)
    {
        return Err(Error::backend(format!(
            "extra mount target '{}' collides with the sandbox home or workspace",
            target.display()
        )));
    }
    Ok(())
}

fn add_root_mounts(command: &mut Command) -> Result<(), Error> {
    require_directory(Path::new("/usr"))?;
    command.arg("--ro-bind").arg("/usr").arg("/usr");

    for path in MERGED_ROOTS {
        let path = Path::new(path);
        match classify_merged_root(path)? {
            Some(MergedRoot::Symlink(target)) => {
                command.arg("--symlink").arg(target).arg(path);
            }
            Some(MergedRoot::Directory) => {
                command.arg("--ro-bind").arg(path).arg(path);
            }
            None => {}
        }
    }

    for path in etc_mount_entries(Path::new("/"))? {
        command.arg("--ro-bind").arg(&path).arg(&path);
    }

    Ok(())
}

fn require_directory(path: &Path) -> Result<(), Error> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(Error::backend(format!(
            "required host path '{}' is not a directory; rustwrap cannot construct its sandbox \
             root",
            path.display()
        ))),
        Err(error) => Err(Error::backend(format!(
            "required host directory '{}' is missing or unreadable ({error}); rustwrap cannot \
             construct its sandbox root",
            path.display()
        ))),
    }
}

enum MergedRoot {
    Symlink(PathBuf),
    Directory,
}

/// A normal usrmerge system exposes /bin, /sbin, /lib and /lib64 as symlinks.
/// A simple non-usrmerge system can expose those paths as real directories.
fn classify_merged_root(path: &Path) -> Result<Option<MergedRoot>, Error> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(Error::backend(format!(
                "cannot inspect host path '{}': {error}",
                path.display()
            )));
        }
    };

    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        let target = fs::read_link(path).map_err(|error| {
            Error::backend(format!(
                "cannot read host symlink '{}': {error}",
                path.display()
            ))
        })?;
        Ok(Some(MergedRoot::Symlink(target)))
    } else if file_type.is_dir() {
        Ok(Some(MergedRoot::Directory))
    } else {
        Err(Error::backend(format!(
            "host path '{}' must be a directory or symlink so it can be exposed in the sandbox",
            path.display()
        )))
    }
}

fn etc_mount_entries(host_root: &Path) -> Result<Vec<PathBuf>, Error> {
    let mut entries = Vec::new();

    for relative in REQUIRED_ETC_FILES {
        let path = host_root.join(relative);
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => entries.push(path),
            Ok(_) => {
                return Err(Error::backend(format!(
                    "required host path '{}' is not a regular file; rustwrap cannot construct its \
                     sandbox root",
                    path.display()
                )));
            }
            Err(error) => {
                return Err(Error::backend(format!(
                    "required host file '{}' is missing or unreadable ({error}); rustwrap cannot \
                     construct its sandbox root",
                    path.display()
                )));
            }
        }
    }

    for relative in OPTIONAL_ETC_PATHS {
        let path = host_root.join(relative);
        if fs::metadata(&path).is_ok() {
            entries.push(path);
        }
    }

    Ok(entries)
}

/// Resolve Bubblewrap from the host PATH. Relative and empty PATH entries are
/// ignored, and a candidate below the workspace is never trusted as the
/// sandbox runner: it would execute project-controlled code outside the
/// sandbox before any isolation is established.
fn resolve_bwrap(path: Option<&OsStr>, workspace: &Path) -> Result<PathBuf, Error> {
    let path = path.ok_or_else(|| {
        Error::backend(format!(
            "cannot find '{BWRAP}': PATH is not set; install bubblewrap and rerun rustwrap"
        ))
    })?;

    let mut found_only_in_workspace = false;
    for directory in env::split_paths(path) {
        if directory.as_os_str().is_empty() || !directory.is_absolute() {
            continue;
        }

        let candidate = directory.join(BWRAP);
        let Ok(metadata) = fs::metadata(&candidate) else {
            continue;
        };
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            continue;
        }
        let Ok(canonical) = fs::canonicalize(&candidate) else {
            continue;
        };
        if canonical.starts_with(workspace) {
            found_only_in_workspace = true;
            continue;
        }
        return Ok(canonical);
    }

    if found_only_in_workspace {
        Err(Error::backend(format!(
            "found '{BWRAP}' only inside the workspace, which is not trusted to provide the \
             sandbox runner; install bubblewrap outside the workspace and put it on PATH"
        )))
    } else {
        Err(Error::backend(format!(
            "bubblewrap executable '{BWRAP}' was not found on PATH; install bubblewrap and rerun \
             rustwrap"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{IpcPolicy, SessionContext};
    use crate::test_support::{TestDir, host_environment};
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::os::unix::fs::symlink;

    fn session(directory: &TestDir) -> Session {
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        Session::prepare(
            vec![
                OsString::from("sh"),
                OsString::from("-c"),
                OsString::from("printf hello"),
            ],
            &workspace,
            &host_environment(&home),
            1000,
        )
        .expect("session should be built")
    }

    fn session_with_mounts(directory: &TestDir, mounts: Vec<BindMount>) -> Session {
        session_with_mounts_and_ipc(directory, mounts, IpcPolicy::Private)
    }

    fn session_with_mounts_and_ipc(
        directory: &TestDir,
        mounts: Vec<BindMount>,
        ipc_policy: IpcPolicy,
    ) -> Session {
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        SessionContext::prepare(&workspace, &host_environment(&home), 1000)
            .expect("context should be built")
            .into_session_with_ipc(
                vec![
                    OsString::from("sh"),
                    OsString::from("-c"),
                    OsString::from("true"),
                ],
                BTreeMap::new(),
                mounts,
                ipc_policy,
            )
            .expect("session with mounts should be built")
    }

    fn args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect()
    }

    fn sequence_position(args: &[String], sequence: &[&str]) -> Option<usize> {
        args.windows(sequence.len()).position(|window| {
            window
                .iter()
                .zip(sequence)
                .all(|(left, right)| left == right)
        })
    }

    fn command_environment(command: &Command) -> BTreeMap<String, String> {
        command
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value
                        .expect("the backend sets an explicit value for every environment variable")
                        .to_string_lossy()
                        .into_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn command_uses_a_fresh_root_and_curated_etc() {
        let directory = TestDir::new("bwrap-command");
        let session = session(&directory);
        let backend = BubblewrapBackend::with_program("/test/bwrap");
        let prepared = backend.prepare(&session).expect("prepare should succeed");
        let command = prepared.command();
        let args = args(command);

        assert_eq!(command.get_program(), "/test/bwrap");
        assert!(
            args.windows(3)
                .any(|window| window == ["--ro-bind", "/usr", "/usr"])
        );
        assert!(
            !args
                .windows(3)
                .any(|window| window == ["--ro-bind", "/", "/"])
        );
        assert!(
            !args
                .windows(3)
                .any(|window| window == ["--ro-bind", "/etc", "/etc"])
        );
        for required in REQUIRED_ETC_FILES {
            let path = format!("/{required}");
            assert!(
                args.windows(3).any(|window| {
                    window[0] == "--ro-bind" && window[1] == path && window[2] == path
                }),
                "missing curated /etc entry {path}"
            );
        }
        for forbidden in [
            "/etc/shadow",
            "/etc/gshadow",
            "/etc/ssh",
            "/etc/ssl/private",
            "/run/docker.sock",
        ] {
            assert!(
                !args.iter().any(|argument| argument == forbidden),
                "{forbidden} must not be exposed"
            );
        }
    }

    #[test]
    fn command_namespaces_and_cleanup_are_restricted() {
        let directory = TestDir::new("bwrap-namespaces");
        let session = session(&directory);
        let prepared = BubblewrapBackend::with_program("/test/bwrap")
            .prepare(&session)
            .expect("prepare should succeed");
        let args = args(prepared.command());

        for flag in [
            "--unshare-user",
            "--unshare-pid",
            "--unshare-uts",
            "--unshare-cgroup-try",
            "--unshare-ipc",
            "--die-with-parent",
        ] {
            assert!(
                args.iter().any(|argument| argument == flag),
                "missing {flag}"
            );
        }
        for forbidden in ["--unshare-net", "--disable-userns", "--new-session"] {
            assert!(
                !args.iter().any(|argument| argument == forbidden),
                "{forbidden} must not be used"
            );
        }
    }

    #[test]
    fn shared_x11_ipc_omits_only_the_ipc_unshare_flag() {
        let directory = TestDir::new("bwrap-shared-ipc");
        let session = session_with_mounts_and_ipc(&directory, Vec::new(), IpcPolicy::SharedForX11);
        let prepared = BubblewrapBackend::with_program("/test/bwrap")
            .prepare(&session)
            .expect("prepare should succeed");
        let args = args(prepared.command());

        assert!(!args.iter().any(|argument| argument == "--unshare-ipc"));
        for flag in [
            "--unshare-user",
            "--unshare-pid",
            "--unshare-uts",
            "--unshare-cgroup-try",
        ] {
            assert!(
                args.iter().any(|argument| argument == flag),
                "missing {flag}"
            );
        }
    }

    #[test]
    fn home_is_mounted_before_the_workspace() {
        let directory = TestDir::new("bwrap-order");
        let session = session(&directory);
        let prepared = BubblewrapBackend::with_program("/test/bwrap")
            .prepare(&session)
            .expect("prepare should succeed");
        let args = args(prepared.command());

        let home = session.home().to_string_lossy().into_owned();
        let workspace = session.workspace().to_string_lossy().into_owned();
        let empty_tmp = sequence_position(&args, &["--tmpfs", "/tmp"]).unwrap();
        let home_tmp = sequence_position(&args, &["--tmpfs", &home]).unwrap();
        let workspace_bind = sequence_position(&args, &["--bind", &workspace, &workspace]).unwrap();
        assert!(empty_tmp < home_tmp);
        assert!(home_tmp < workspace_bind);
        assert!(sequence_position(&args, &["--chmod", "0700", &home]).is_some());
        assert!(
            sequence_position(&args, &["--bind", &home, &home]).is_none(),
            "HOME must be a synthetic tmpfs, not a host bind"
        );
        assert!(sequence_position(&args, &["--chdir", &workspace]).is_some());
        assert_eq!(
            &args[args.iter().position(|argument| argument == "--").unwrap() + 1..],
            ["sh", "-c", "printf hello"]
        );
    }

    #[test]
    fn environment_is_rebuilt_from_the_session() {
        let directory = TestDir::new("bwrap-env");
        let session = session(&directory);
        let prepared = BubblewrapBackend::with_program("/test/bwrap")
            .prepare(&session)
            .expect("prepare should succeed");
        let command = prepared.command();
        let args = args(command);

        assert!(!args.iter().any(|argument| argument == "--clearenv"));
        assert!(!args.iter().any(|argument| argument == "--setenv"));

        let expected: BTreeMap<String, String> = session
            .environment()
            .iter()
            .map(|(name, value)| (name.clone(), value.to_string_lossy().into_owned()))
            .collect();
        let actual = command_environment(command);
        assert_eq!(actual, expected);
        assert_eq!(
            actual.get("PATH").map(String::as_str),
            Some(crate::session::SANDBOX_PATH)
        );
        assert_eq!(
            actual.get("HOME").map(String::as_str),
            Some(session.home().to_string_lossy().as_ref())
        );
        assert_eq!(actual.get("TMPDIR").map(String::as_str), Some("/tmp"));
    }

    #[test]
    fn environment_values_do_not_appear_in_bwrap_arguments() {
        let directory = TestDir::new("bwrap-env-argv");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let secret = "sk-live-rustwrap-unit-secret-7f3a";
        let mut host = host_environment(&home);
        host.tz = Some(OsString::from(secret));
        let session = Session::prepare(vec![OsString::from("true")], &workspace, &host, 1000)
            .expect("session should be built");
        let prepared = BubblewrapBackend::with_program("/test/bwrap")
            .prepare(&session)
            .expect("prepare should succeed");
        let command = prepared.command();
        let args = args(command);

        assert!(
            !args.iter().any(|argument| argument.contains(secret)),
            "the environment value leaked into Bubblewrap's arguments"
        );
        assert!(
            !args.iter().any(|argument| argument == "TZ"),
            "the environment name leaked into Bubblewrap's arguments"
        );
        for flag in ["--clearenv", "--setenv"] {
            assert!(
                !args.iter().any(|argument| argument == flag),
                "{flag} must not be used for environment passing"
            );
        }
        assert_eq!(
            command_environment(command).get("TZ").map(String::as_str),
            Some(secret)
        );
    }

    #[test]
    fn classifies_usrmerge_links_and_non_usrmerge_directories() {
        let directory = TestDir::new("bwrap-merged");
        let bin = directory.dir("bin");
        let link = directory.path().join("bin-link");
        symlink("usr/bin", &link).unwrap();
        let file = directory.path().join("bin-file");
        fs::write(&file, "").unwrap();

        match classify_merged_root(&bin).unwrap() {
            Some(MergedRoot::Directory) => {}
            _ => panic!("a real bin directory should be bound"),
        }
        match classify_merged_root(&link).unwrap() {
            Some(MergedRoot::Symlink(target)) => assert_eq!(target, Path::new("usr/bin")),
            _ => panic!("a bin symlink should be reproduced"),
        }
        assert!(
            classify_merged_root(&directory.path().join("missing"))
                .unwrap()
                .is_none()
        );
        assert!(classify_merged_root(&file).is_err());
    }

    #[test]
    fn required_etc_entries_fail_and_optional_entries_are_skipped() {
        let directory = TestDir::new("bwrap-etc");
        let root = directory.path();
        for relative in REQUIRED_ETC_FILES {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "test").unwrap();
        }
        fs::create_dir_all(root.join("etc/ssl/certs")).unwrap();
        fs::create_dir_all(root.join("etc/fonts")).unwrap();
        fs::create_dir_all(root.join("etc/X11")).unwrap();
        fs::write(root.join("etc/gai.conf"), "test").unwrap();

        let entries = etc_mount_entries(root).unwrap();
        assert!(entries.contains(&root.join("etc/gai.conf")));
        assert!(entries.contains(&root.join("etc/ssl/certs")));
        assert!(entries.contains(&root.join("etc/fonts")));
        assert!(entries.contains(&root.join("etc/X11")));
        assert!(!entries.contains(&root.join("etc/terminfo")));
        for required in REQUIRED_ETC_FILES {
            assert!(entries.contains(&root.join(required)));
        }

        let missing = TestDir::new("bwrap-etc-missing");
        for relative in REQUIRED_ETC_FILES {
            if *relative == "etc/hosts" {
                continue;
            }
            let path = missing.path().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "test").unwrap();
        }
        let error = etc_mount_entries(missing.path()).expect_err("missing hosts should fail");
        assert!(error.to_string().contains("/etc/hosts"));
    }

    #[test]
    fn resolves_bwrap_from_path_but_never_from_the_workspace() {
        let directory = TestDir::new("bwrap-resolve");
        let workspace = directory.dir("workspace");
        let inside_bin = workspace.join("bin");
        fs::create_dir_all(&inside_bin).unwrap();
        write_executable(&inside_bin.join("bwrap"));

        let outside_bin = directory.dir("outside-bin");
        write_executable(&outside_bin.join("bwrap"));
        let path = env::join_paths([&inside_bin, &outside_bin]).unwrap();
        let resolved = resolve_bwrap(Some(&path), &fs::canonicalize(&workspace).unwrap()).unwrap();
        assert_eq!(
            resolved,
            fs::canonicalize(outside_bin.join("bwrap")).unwrap()
        );

        let only_inside = env::join_paths([&inside_bin]).unwrap();
        let error = resolve_bwrap(Some(&only_inside), &fs::canonicalize(&workspace).unwrap())
            .expect_err("workspace bwrap must be refused");
        assert!(error.to_string().contains("inside the workspace"));

        let missing = resolve_bwrap(Some(OsStr::new("")), &fs::canonicalize(&workspace).unwrap())
            .expect_err("empty PATH must fail");
        assert!(missing.to_string().contains("not found on PATH"));
        assert!(resolve_bwrap(None, &workspace).is_err());
    }

    #[test]
    fn non_executable_candidates_are_skipped() {
        let directory = TestDir::new("bwrap-resolution-non-exec");
        let workspace = directory.dir("workspace");
        let bin = directory.dir("bin");
        fs::write(bin.join("bwrap"), "#!/bin/sh\n").unwrap();
        let path = env::join_paths([&bin]).unwrap();
        assert!(resolve_bwrap(Some(&path), &fs::canonicalize(&workspace).unwrap()).is_err());
    }

    #[test]
    fn extra_mounts_are_ordered_between_home_and_workspace() {
        let directory = TestDir::new("bwrap-extra-order");
        let source_parent = directory.dir("source-parent");
        let source_child = directory.dir("source-child");
        let home = directory.dir("home");
        let parent_target = home.join("a");
        let child_target = parent_target.join("b");
        let session = session_with_mounts(
            &directory,
            vec![
                BindMount::read_write(&source_child, &child_target),
                BindMount::read_only(&source_parent, &parent_target),
            ],
        );
        let prepared = BubblewrapBackend::with_program("/test/bwrap")
            .prepare(&session)
            .expect("prepare should succeed");
        let args = args(prepared.command());
        let home = home.to_string_lossy().into_owned();
        let workspace = session.workspace().to_string_lossy().into_owned();
        let parent_target = parent_target.to_string_lossy().into_owned();
        let child_target = child_target.to_string_lossy().into_owned();
        let source_parent = fs::canonicalize(source_parent).unwrap();
        let source_child = fs::canonicalize(source_child).unwrap();
        let source_parent = source_parent.to_string_lossy().into_owned();
        let source_child = source_child.to_string_lossy().into_owned();

        let home_mount = sequence_position(&args, &["--tmpfs", &home]).unwrap();
        let parent = sequence_position(&args, &["--ro-bind", &source_parent, &parent_target])
            .expect("parent extra mount should be present");
        let child = sequence_position(&args, &["--bind", &source_child, &child_target])
            .expect("child extra mount should be present");
        let workspace_bind = sequence_position(&args, &["--bind", &workspace, &workspace]).unwrap();
        assert!(home_mount < parent);
        assert!(parent < child);
        assert!(child < workspace_bind);
    }

    #[test]
    fn extra_mounts_may_not_overlay_bwrap_managed_roots() {
        let directory = TestDir::new("bwrap-extra-guard");
        let source = directory.dir("source");
        let session = session_with_mounts(&directory, Vec::new());
        for target in [
            "/usr/local/extra",
            "/etc/extra",
            "/proc/extra",
            "/dev/extra",
            "/sys/extra",
            "/tmp",
        ] {
            let mount = BindMount::read_only(&source, target);
            assert!(
                validate_extra_mount_target(&mount, &session).is_err(),
                "{target} should not be a valid extra mount target"
            );
        }
        let nested_tmp = BindMount::read_only(&source, "/tmp/runtime");
        assert!(
            validate_extra_mount_target(&nested_tmp, &session).is_ok(),
            "nested mounts under the private tmpfs are intentional"
        );
        let inside_home = BindMount::read_only(&source, session.home().join("runtime"));
        assert!(validate_extra_mount_target(&inside_home, &session).is_ok());
    }

    #[test]
    fn graphics_mounts_use_the_explicit_backend_flags() {
        use std::os::unix::net::UnixListener;

        let directory = TestDir::new("bwrap-graphics-mounts");
        let socket_path = directory.path().join("wayland-test");
        let _listener = UnixListener::bind(&socket_path).unwrap();
        let session = session_with_mounts(
            &directory,
            vec![
                BindMount::device("/dev/null", "/dev/dri/card0"),
                BindMount::socket(&socket_path, &socket_path),
                BindMount::kernel_read_only("/sys", "/sys"),
            ],
        );
        let prepared = BubblewrapBackend::with_program("/test/bwrap")
            .prepare(&session)
            .expect("prepare should succeed");
        let args = args(prepared.command());

        assert!(sequence_position(&args, &["--dev-bind", "/dev/null", "/dev/dri/card0"]).is_some());
        let socket_path = socket_path.to_string_lossy();
        assert!(
            sequence_position(
                &args,
                &["--ro-bind", socket_path.as_ref(), socket_path.as_ref()]
            )
            .is_some()
        );
        assert!(sequence_position(&args, &["--ro-bind", "/sys", "/sys"]).is_some());
        assert!(
            !args.windows(3).any(|window| {
                window[0] == "--bind" && window[1] == "/dev/null" && window[2] == "/dev/dri/card0"
            }),
            "device mounts must not use an ordinary writable bind"
        );
    }

    #[test]
    fn device_socket_and_sysfs_targets_stay_narrow() {
        let directory = TestDir::new("bwrap-graphics-guards");
        let session = session_with_mounts(&directory, Vec::new());

        let allowed_device = BindMount::device("/dev/null", "/dev/dri/card0");
        assert!(validate_extra_mount_target(&allowed_device, &session).is_ok());
        let allowed_sysfs = BindMount::kernel_read_only("/sys", "/sys");
        assert!(validate_extra_mount_target(&allowed_sysfs, &session).is_ok());

        for target in [
            "/dev/shm/evil",
            "/dev/input/event0",
            "/dev/null",
            "/dev/dri",
            "/dev/nvidia-caps",
        ] {
            let mount = BindMount::device("/dev/null", target);
            assert!(
                validate_extra_mount_target(&mount, &session).is_err(),
                "device target {target} should be refused"
            );
        }
        for target in ["/sys", "/sys/class", "/sys/devices"] {
            let mount = BindMount::read_only("/tmp/source", target);
            assert!(
                validate_extra_mount_target(&mount, &session).is_err(),
                "ordinary path target {target} over sysfs should be refused"
            );
        }
        for target in [
            "/run/docker.sock",
            "/run/user/1000/ssh-agent.sock",
            "/run/user/1000/custom-display",
        ] {
            let socket = BindMount::socket(target, target);
            assert!(
                validate_extra_mount_target(&socket, &session).is_err(),
                "non-display socket target {target} should be refused"
            );
        }
        for target in ["/tmp/.X11-unix/X0", "/run/user/1000/wayland-1"] {
            let socket = BindMount::socket(target, target);
            assert!(
                validate_extra_mount_target(&socket, &session).is_ok(),
                "display socket target {target} should be accepted"
            );
        }
        let relocated = BindMount::socket("/run/user/1000/wayland-1", "/run/user/1000/wayland-2");
        assert!(validate_extra_mount_target(&relocated, &session).is_err());
        let socket = BindMount::socket("/tmp/source", "/dev/sock");
        assert!(validate_extra_mount_target(&socket, &session).is_err());
        let widened_sysfs = BindMount::kernel_read_only("/tmp/source", "/sys");
        assert!(validate_extra_mount_target(&widened_sysfs, &session).is_err());
    }

    #[test]
    fn probe_uses_the_namespace_set_without_exposing_network() {
        let directory = TestDir::new("bwrap-probe-args");
        let program = directory.path().join("bwrap");
        let capture = directory.path().join("args");
        write_script(
            &program,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 0\n",
                capture.display()
            ),
        );
        let workspace = directory.dir("workspace");

        let probe = BubblewrapBackend::with_program(program)
            .probe(&workspace)
            .expect("the probe script should report success");

        assert!(probe.summary().contains("namespaces used by rustwrap"));
        let captured = fs::read_to_string(&capture).expect("probe arguments should be captured");
        let args: Vec<String> = captured.lines().map(str::to_owned).collect();
        for flag in [
            "--unshare-user",
            "--unshare-pid",
            "--unshare-uts",
            "--unshare-cgroup-try",
            "--die-with-parent",
            "--unshare-ipc",
        ] {
            assert!(
                args.iter().any(|argument| argument == flag),
                "missing {flag}: {args:?}"
            );
        }
        assert!(
            sequence_position(&args, &["--ro-bind", "/", "/"]).is_some(),
            "probe should avoid host writes: {args:?}"
        );
        assert!(
            sequence_position(&args, &["--", "/bin/true"]).is_some(),
            "probe should execute only a no-op: {args:?}"
        );
        assert!(
            !args.iter().any(|argument| argument == "--unshare-net"),
            "the backend shares the host network: {args:?}"
        );
    }

    #[test]
    fn probe_fails_closed_when_namespaces_are_unavailable() {
        let directory = TestDir::new("bwrap-probe-failure");
        let program = directory.path().join("bwrap");
        write_script(
            &program,
            "#!/bin/sh\nprintf 'namespace creation denied\\n' >&2\nexit 42\n",
        );
        let workspace = directory.dir("workspace");

        let error = BubblewrapBackend::with_program(program)
            .probe(&workspace)
            .expect_err("a failed namespace probe must be reported");
        let message = error.to_string();
        assert!(message.contains("could not start with the required namespaces"));
        assert!(message.contains("namespace creation denied"));
        assert!(message.contains("unprivileged user namespaces"));
    }

    fn write_executable(path: &Path) {
        write_script(path, "#!/bin/sh\nexit 0\n");
    }

    fn write_script(path: &Path, contents: &str) {
        fs::write(path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}
