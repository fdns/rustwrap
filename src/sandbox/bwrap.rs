use crate::error::Error;
use crate::sandbox::{PreparedLaunch, SandboxBackend};
use crate::session::Session;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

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

    fn prepare(&self, session: &Session) -> Result<PreparedLaunch, Error> {
        let program = self.resolve_program(session.workspace())?;
        let mut command = Command::new(program);

        command.args([
            "--unshare-user",
            "--unshare-pid",
            "--unshare-uts",
            "--unshare-cgroup-try",
            "--unshare-ipc",
            "--die-with-parent",
        ]);

        add_root_mounts(&mut command)?;

        // /tmp is created before HOME so that a home below /tmp can be mounted
        // inside it. HOME is created before the workspace so a workspace below
        // HOME can be mounted inside the synthetic home.
        command.arg("--proc").arg("/proc");
        command.arg("--dev").arg("/dev");
        command.arg("--tmpfs").arg("/tmp");
        command.arg("--tmpfs").arg(session.home());
        command.arg("--chmod").arg("0700").arg(session.home());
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
        fs::write(root.join("etc/gai.conf"), "test").unwrap();

        let entries = etc_mount_entries(root).unwrap();
        assert!(entries.contains(&root.join("etc/gai.conf")));
        assert!(entries.contains(&root.join("etc/ssl/certs")));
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

    fn write_executable(path: &Path) {
        fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}
