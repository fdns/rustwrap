use crate::error::Error;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

/// The PATH exposed inside the sandbox. It is fixed rather than inherited from
/// the host so that project-local or personal executable directories cannot
/// silently enter the sandbox environment.
pub const SANDBOX_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

const TERM_MAX_LENGTH: usize = 64;

/// Host directories that are always refused as a workspace, including their
/// descendants. `/tmp` and `/home` are handled separately because their
/// subdirectories are valid project locations.
const PROTECTED_SYSTEM_ROOTS: &[&str] = &[
    "/usr", "/etc", "/var", "/run", "/proc", "/sys", "/dev", "/boot", "/root", "/bin", "/sbin",
    "/lib", "/lib64",
];

/// Exact host locations that cannot be used as the synthetic HOME. A user home
/// below one of these locations (for example `/var/home/alice`) is valid.
const CRITICAL_SYSTEM_DIRECTORIES: &[&str] = &[
    "/",
    "/usr",
    "/usr/bin",
    "/usr/sbin",
    "/usr/lib",
    "/usr/lib64",
    "/usr/local",
    "/etc",
    "/var",
    "/tmp",
    "/run",
    "/proc",
    "/sys",
    "/dev",
    "/boot",
    "/home",
    "/root",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
];

/// The subset of the host environment that is allowed to influence a sandbox
/// session. Values not listed here are never copied into a session.
#[derive(Debug, Clone, Default)]
pub struct HostEnvironment {
    pub home: Option<OsString>,
    pub user: Option<OsString>,
    pub logname: Option<OsString>,
    pub shell: Option<OsString>,
    pub term: Option<OsString>,
    pub lang: Option<OsString>,
    pub lc_all: Option<OsString>,
    pub lc_ctype: Option<OsString>,
    pub tz: Option<OsString>,
}

impl HostEnvironment {
    /// Snapshot only the host variables that the session environment may use.
    pub fn from_process() -> Self {
        Self {
            home: non_empty(std::env::var_os("HOME")),
            user: non_empty(std::env::var_os("USER")),
            logname: non_empty(std::env::var_os("LOGNAME")),
            shell: non_empty(std::env::var_os("SHELL")),
            term: non_empty(std::env::var_os("TERM")),
            lang: non_empty(std::env::var_os("LANG")),
            lc_all: non_empty(std::env::var_os("LC_ALL")),
            lc_ctype: non_empty(std::env::var_os("LC_CTYPE")),
            tz: non_empty(std::env::var_os("TZ")),
        }
    }
}

/// A validated sandbox session. It deliberately contains no backend-specific
/// information: backends receive these paths, environment values, and argv.
#[derive(Debug, Clone)]
pub struct Session {
    workspace: PathBuf,
    home: PathBuf,
    command: Vec<OsString>,
    environment: BTreeMap<String, OsString>,
}

impl Session {
    /// Resolve the host identity and workspace and build the environment that
    /// will be present inside the sandbox.
    ///
    /// `euid` is supplied so the root check can be unit tested without changing
    /// the process identity.
    pub fn prepare(
        command: Vec<OsString>,
        cwd: &Path,
        host: &HostEnvironment,
        euid: u32,
    ) -> Result<Self, Error> {
        ensure_not_root(euid)?;

        if command.is_empty() || command[0].is_empty() {
            return Err(Error::usage("no command was given"));
        }

        let passwd = lookup_passwd(euid);
        let home_value = non_empty(host.home.clone())
            .map(PathBuf::from)
            .or_else(|| passwd.as_ref().and_then(|entry| entry.home.clone()))
            .ok_or_else(|| {
                Error::refused(format!(
                    "cannot determine the host home directory: HOME is unset and no passwd entry \
                     for UID {euid} was found"
                ))
            })?;
        let home = resolve_home(&home_value)?;

        let workspace = fs::canonicalize(cwd).map_err(|error| {
            Error::refused(format!(
                "cannot resolve the current directory '{}': {error}",
                cwd.display()
            ))
        })?;
        if !workspace.is_dir() {
            return Err(Error::refused(format!(
                "workspace '{}' is not a directory",
                workspace.display()
            )));
        }
        validate_workspace(&workspace, &home)?;

        let user = non_empty(host.user.clone())
            .or_else(|| non_empty(host.logname.clone()))
            .or_else(|| passwd.as_ref().map(|entry| entry.name.clone()))
            .ok_or_else(|| {
                Error::refused(format!(
                    "cannot determine the user name: USER and LOGNAME are unset and no passwd \
                     entry for UID {euid} was found"
                ))
            })?;
        let logname = non_empty(host.logname.clone())
            .or_else(|| non_empty(host.user.clone()))
            .or_else(|| passwd.as_ref().map(|entry| entry.name.clone()))
            .unwrap_or_else(|| user.clone());
        let shell = resolve_shell(host, passwd.as_ref());

        let mut environment = BTreeMap::new();
        environment.insert("HOME".to_owned(), home.clone().into_os_string());
        environment.insert("PATH".to_owned(), OsString::from(SANDBOX_PATH));
        environment.insert("USER".to_owned(), user);
        environment.insert("LOGNAME".to_owned(), logname);
        environment.insert("SHELL".to_owned(), shell);
        environment.insert("TERM".to_owned(), select_term(host.term.as_deref()));
        for (key, value) in [
            ("LANG", host.lang.as_ref()),
            ("LC_ALL", host.lc_all.as_ref()),
            ("LC_CTYPE", host.lc_ctype.as_ref()),
            ("TZ", host.tz.as_ref()),
        ] {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                environment.insert(key.to_owned(), value.clone());
            }
        }
        environment.insert("TMPDIR".to_owned(), OsString::from("/tmp"));
        environment.insert("PWD".to_owned(), workspace.as_os_str().to_os_string());

        Ok(Self {
            workspace,
            home,
            command,
            environment,
        })
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn command(&self) -> &[OsString] {
        &self.command
    }

    pub fn environment(&self) -> &BTreeMap<String, OsString> {
        &self.environment
    }
}

/// Refuse to wrap an agent when rustwrap itself has root authority.
pub fn ensure_not_root(euid: u32) -> Result<(), Error> {
    if euid == 0 {
        Err(Error::refused(
            "refusing to run as root (effective UID 0); run rustwrap as an unprivileged user",
        ))
    } else {
        Ok(())
    }
}

/// Return the effective UID of the current process.
pub fn current_euid() -> u32 {
    // SAFETY: geteuid has no preconditions, takes no arguments, and does not
    // modify process state. It is provided by the C runtime on Unix systems.
    unsafe { geteuid() }
}

unsafe extern "C" {
    fn geteuid() -> u32;
}

/// Validate a canonical workspace against the canonical home directory.
pub fn validate_workspace(workspace: &Path, home: &Path) -> Result<(), Error> {
    if !workspace.is_absolute() {
        return Err(Error::refused(format!(
            "workspace '{}' is not an absolute path",
            workspace.display()
        )));
    }
    if !home.is_absolute() {
        return Err(Error::refused(format!(
            "home directory '{}' is not an absolute path",
            home.display()
        )));
    }
    if workspace == Path::new("/") {
        return Err(Error::refused(
            "refusing to use the filesystem root as the workspace",
        ));
    }
    if workspace == home {
        return Err(Error::refused(format!(
            "refusing to use the home directory '{}' as the workspace",
            home.display()
        )));
    }
    if home.starts_with(workspace) {
        return Err(Error::refused(format!(
            "refusing to use '{}' as the workspace because it contains the home directory '{}'",
            workspace.display(),
            home.display()
        )));
    }

    // The user's project may be anywhere below their home, including under a
    // path that is otherwise a protected system tree (for example /var/home).
    if workspace.starts_with(home) {
        return Ok(());
    }

    // /tmp and /home themselves are system directories, but their
    // subdirectories are normal project locations.
    for root in ["/tmp", "/home"] {
        let root = Path::new(root);
        if workspace == root {
            return Err(workspace_inside_system_error(workspace, root));
        }
        if workspace.starts_with(root) {
            return Ok(());
        }
    }

    for root in PROTECTED_SYSTEM_ROOTS {
        let root = Path::new(root);
        if workspace.starts_with(root) {
            return Err(workspace_inside_system_error(workspace, root));
        }
    }

    Ok(())
}

fn workspace_inside_system_error(workspace: &Path, root: &Path) -> Error {
    Error::refused(format!(
        "refusing to use '{}' as the workspace because it is inside the critical system \
         directory '{}'",
        workspace.display(),
        root.display()
    ))
}

fn resolve_home(raw: &Path) -> Result<PathBuf, Error> {
    if !raw.is_absolute() {
        return Err(Error::refused(format!(
            "home directory '{}' must be an absolute path",
            raw.display()
        )));
    }
    let home = fs::canonicalize(raw).map_err(|error| {
        Error::refused(format!(
            "cannot resolve the host home directory '{}': {error}",
            raw.display()
        ))
    })?;
    if !home.is_dir() {
        return Err(Error::refused(format!(
            "host home directory '{}' is not a directory",
            home.display()
        )));
    }
    if home == Path::new("/")
        || CRITICAL_SYSTEM_DIRECTORIES
            .iter()
            .any(|directory| home == Path::new(directory))
    {
        return Err(Error::refused(format!(
            "host home directory '{}' is a critical system directory",
            home.display()
        )));
    }
    Ok(home)
}

fn resolve_shell(host: &HostEnvironment, passwd: Option<&PasswdEntry>) -> OsString {
    host.shell
        .clone()
        .filter(|value| !value.is_empty())
        .filter(|value| Path::new(value).is_absolute())
        .or_else(|| {
            passwd
                .and_then(|entry| entry.shell.clone())
                .filter(|value| Path::new(value).is_absolute())
        })
        .unwrap_or_else(|| OsString::from("/bin/sh"))
}

fn select_term(term: Option<&OsStr>) -> OsString {
    term.and_then(OsStr::to_str)
        .filter(|value| {
            !value.is_empty()
                && value.len() <= TERM_MAX_LENGTH
                && value.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+')
                })
        })
        .map(OsString::from)
        .unwrap_or_else(|| OsString::from("dumb"))
}

fn non_empty(value: Option<OsString>) -> Option<OsString> {
    value.filter(|value| !value.is_empty())
}

struct PasswdEntry {
    name: OsString,
    home: Option<PathBuf>,
    shell: Option<OsString>,
}

fn lookup_passwd(euid: u32) -> Option<PasswdEntry> {
    let contents = fs::read_to_string("/etc/passwd").ok()?;
    for line in contents.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 7 {
            continue;
        }
        let Ok(uid) = fields[2].parse::<u32>() else {
            continue;
        };
        if uid != euid {
            continue;
        }
        return Some(PasswdEntry {
            name: OsString::from(fields[0]),
            home: (!fields[5].is_empty()).then(|| PathBuf::from(fields[5])),
            shell: (!fields[6].is_empty()).then(|| OsString::from(fields[6])),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestDir, host_environment};

    fn reject(workspace: &str, home: &str) -> Error {
        validate_workspace(Path::new(workspace), Path::new(home))
            .expect_err("workspace should be rejected")
    }

    #[test]
    fn root_invocation_is_refused() {
        assert!(ensure_not_root(0).is_err());
        assert!(ensure_not_root(1).is_ok());
        assert!(ensure_not_root(1000).is_ok());
    }

    #[test]
    fn rejects_home_and_its_ancestors() {
        let home = "/home/alice";
        assert!(validate_workspace(Path::new("/"), Path::new(home)).is_err());
        assert!(validate_workspace(Path::new(home), Path::new(home)).is_err());
        assert!(validate_workspace(Path::new("/home"), Path::new(home)).is_err());
        assert!(validate_workspace(Path::new("/home/alice/project"), Path::new(home)).is_ok());

        let home = "/data/users/alice";
        assert!(validate_workspace(Path::new("/data"), Path::new(home)).is_err());
        assert!(validate_workspace(Path::new("/data/users"), Path::new(home)).is_err());
        assert!(
            validate_workspace(Path::new("/data/users/alice/project"), Path::new(home)).is_ok()
        );
    }

    #[test]
    fn rejects_system_trees_but_allows_temp_and_home_projects() {
        let home = "/home/alice";
        for workspace in [
            "/usr",
            "/usr/bin",
            "/usr/share/project",
            "/etc",
            "/etc/ssh",
            "/var",
            "/var/tmp/project",
            "/run",
            "/run/user/1000/project",
            "/proc",
            "/sys",
            "/dev",
            "/boot",
            "/root",
            "/root/project",
            "/tmp",
            "/home",
            "/bin",
            "/sbin",
            "/lib",
            "/lib64",
        ] {
            assert!(
                validate_workspace(Path::new(workspace), Path::new(home)).is_err(),
                "{workspace} should be rejected"
            );
        }

        for workspace in [
            "/tmp/project",
            "/home/alice/project",
            "/home/bob/project",
            "/data/repositories/rustwrap",
            "/opt/project",
        ] {
            assert!(
                validate_workspace(Path::new(workspace), Path::new(home)).is_ok(),
                "{workspace} should be allowed"
            );
        }
    }

    #[test]
    fn rejects_non_absolute_paths() {
        assert!(validate_workspace(Path::new("project"), Path::new("/home/alice")).is_err());
        assert!(validate_workspace(Path::new("/tmp/project"), Path::new("home/alice")).is_err());
    }

    #[test]
    fn allows_a_home_below_a_system_like_prefix() {
        let home = "/var/home/alice";
        let error = reject("/var/home", home);
        assert!(error.to_string().contains("contains the home directory"));
        assert!(validate_workspace(Path::new("/var/home/alice/project"), Path::new(home)).is_ok());
        assert!(validate_workspace(Path::new("/var/home/bob/project"), Path::new(home)).is_err());
    }

    #[test]
    fn build_environment_only_contains_allowed_values() {
        let directory = TestDir::new("session-env");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let mut host = host_environment(&home);
        host.term = Some(OsString::from("xterm-256color"));
        host.lang = Some(OsString::from("en_GB.UTF-8"));
        host.lc_all = Some(OsString::from("C.UTF-8"));
        host.lc_ctype = Some(OsString::from("C.UTF-8"));
        host.tz = Some(OsString::from("Europe/London"));

        let session = Session::prepare(vec![OsString::from("true")], &workspace, &host, 1000)
            .expect("session should be built");

        let expected_keys = [
            "HOME", "LANG", "LC_ALL", "LC_CTYPE", "LOGNAME", "PATH", "PWD", "SHELL", "TERM",
            "TMPDIR", "TZ", "USER",
        ];
        assert_eq!(
            session
                .environment()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            expected_keys
        );
        assert_eq!(
            session.environment().get("HOME").unwrap(),
            fs::canonicalize(&home).unwrap().as_os_str()
        );
        assert_eq!(
            session.environment().get("PWD").unwrap(),
            fs::canonicalize(&workspace).unwrap().as_os_str()
        );
        assert_eq!(session.environment().get("PATH").unwrap(), SANDBOX_PATH);
        assert_eq!(session.environment().get("TERM").unwrap(), "xterm-256color");
        assert_eq!(session.environment().get("TMPDIR").unwrap(), "/tmp");
    }

    #[test]
    fn sanitizes_term_and_drops_unset_locale_values() {
        let directory = TestDir::new("session-term");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let mut host = host_environment(&home);
        host.term = Some(OsString::from("bad\nterminal"));
        host.lang = None;
        host.tz = Some(OsString::new());

        let session = Session::prepare(vec![OsString::from("true")], &workspace, &host, 1000)
            .expect("session should be built");

        assert_eq!(session.environment().get("TERM").unwrap(), "dumb");
        assert!(!session.environment().contains_key("LANG"));
        assert!(!session.environment().contains_key("TZ"));
    }

    #[test]
    fn resolves_a_symlinked_workspace_to_its_canonical_path() {
        let directory = TestDir::new("session-canonical");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let link = directory.path().join("workspace-link");
        std::os::unix::fs::symlink(&workspace, &link).unwrap();

        let session = Session::prepare(
            vec![OsString::from("true")],
            &link,
            &host_environment(&home),
            1000,
        )
        .expect("session should be built");

        assert_eq!(session.workspace(), fs::canonicalize(&workspace).unwrap());
    }
}
