use crate::error::Error;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::FileTypeExt;
use std::path::{Component, Path, PathBuf};

/// The PATH exposed inside the sandbox. It is fixed rather than inherited from
/// the host so that project-local or personal executable directories cannot
/// silently enter the sandbox environment.
pub const SANDBOX_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

const TERM_MAX_LENGTH: usize = 64;

/// Paths owned by the sandbox backend. Ordinary and display-socket mounts may
/// not target these. Graphics device and sysfs mounts are explicit kinds with
/// their own narrower allowlists.
pub(crate) const SANDBOX_RESERVED_ROOTS: &[&str] = &[
    "/usr", "/etc", "/proc", "/dev", "/sys", "/bin", "/sbin", "/lib", "/lib64",
];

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

/// Host variables that are meaningful to DSH and may be forwarded into its
/// sandbox. This is deliberately a short allowlist, not a prefix match.
pub const FORWARDED_DSH_ENV: &[&str] = &[
    "DEEPSEEK_API_KEY",
    "DEEPSEEK_BASE_URL",
    "DEEPSEEK_SEARCH_BASE_URL",
    "DEEPSEEK_SEARCH_API_KEY",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

/// The subset of the host environment that is allowed to influence a sandbox
/// session. Values not listed here are never copied into a session.
#[derive(Clone, Default)]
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
    /// The host PATH, used only by host provisioning to find runtimes.
    pub path: Option<OsString>,
    pub xdg_state_home: Option<OsString>,
    pub dsh_home: Option<OsString>,
    pub dsh_agents_home: Option<OsString>,
    /// npm's cache directory. It is searched read-only for a previously
    /// installed npx DSH package, never mounted wholesale.
    pub npm_cache: Option<OsString>,
    pub cargo_home: Option<OsString>,
    pub rustup_home: Option<OsString>,
    pub display: Option<OsString>,
    pub wayland_display: Option<OsString>,
    pub xauthority: Option<OsString>,
    pub xdg_runtime_dir: Option<OsString>,
    /// DSH-relevant environment variables that may be forwarded. These can
    /// contain secrets, so this type intentionally does not implement Debug.
    pub dsh_env: BTreeMap<String, OsString>,
}

impl HostEnvironment {
    /// Snapshot only the host variables that the session environment may use.
    pub fn from_process() -> Self {
        Self::capture(|name| std::env::var_os(name))
    }

    fn capture(get: impl Fn(&str) -> Option<OsString>) -> Self {
        let forwarded = FORWARDED_DSH_ENV
            .iter()
            .filter_map(|name| non_empty(get(name)).map(|value| ((*name).to_owned(), value)))
            .collect();
        Self {
            home: non_empty(get("HOME")),
            user: non_empty(get("USER")),
            logname: non_empty(get("LOGNAME")),
            shell: non_empty(get("SHELL")),
            term: non_empty(get("TERM")),
            lang: non_empty(get("LANG")),
            lc_all: non_empty(get("LC_ALL")),
            lc_ctype: non_empty(get("LC_CTYPE")),
            tz: non_empty(get("TZ")),
            path: non_empty(get("PATH")),
            xdg_state_home: non_empty(get("XDG_STATE_HOME")),
            dsh_home: non_empty(get("DSH_HOME")),
            dsh_agents_home: non_empty(get("DSH_AGENTS_HOME")),
            npm_cache: non_empty(get("NPM_CONFIG_CACHE"))
                .or_else(|| non_empty(get("npm_config_cache"))),
            cargo_home: non_empty(get("CARGO_HOME")),
            rustup_home: non_empty(get("RUSTUP_HOME")),
            display: non_empty(get("DISPLAY")),
            wayland_display: non_empty(get("WAYLAND_DISPLAY")),
            xauthority: non_empty(get("XAUTHORITY")),
            xdg_runtime_dir: non_empty(get("XDG_RUNTIME_DIR")),
            dsh_env: forwarded,
        }
    }
}

/// Access mode of a host path exposed inside the sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountAccess {
    ReadOnly,
    ReadWrite,
}

/// How a host path is exposed inside the sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountKind {
    /// Ordinary runtime, configuration, or state file/directory access.
    Path,
    /// A character device or device node exposed with dev-bind semantics.
    Device,
    /// A Unix socket exposed read-only at its original display path.
    Socket,
    /// The narrow read-only sysfs view used for GPU discovery.
    KernelFs,
}

/// Namespace sharing policy for a resolved session. IPC is private by default;
/// only X11 may request the host IPC namespace for MIT-SHM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IpcPolicy {
    #[default]
    Private,
    SharedForX11,
}

/// A host path that a resolved launch needs inside the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindMount {
    source: PathBuf,
    target: PathBuf,
    access: MountAccess,
    kind: MountKind,
}

impl BindMount {
    pub fn read_only(source: impl Into<PathBuf>, target: impl Into<PathBuf>) -> Self {
        Self::new(source, target, MountAccess::ReadOnly, MountKind::Path)
    }

    pub fn read_write(source: impl Into<PathBuf>, target: impl Into<PathBuf>) -> Self {
        Self::new(source, target, MountAccess::ReadWrite, MountKind::Path)
    }

    /// A device node exposed with dev-bind semantics.
    pub fn device(source: impl Into<PathBuf>, target: impl Into<PathBuf>) -> Self {
        Self::new(source, target, MountAccess::ReadWrite, MountKind::Device)
    }

    /// A Unix socket exposed read-only at its original path.
    pub fn socket(source: impl Into<PathBuf>, target: impl Into<PathBuf>) -> Self {
        Self::new(source, target, MountAccess::ReadOnly, MountKind::Socket)
    }

    /// The host sysfs tree, read-only, for GPU/device discovery.
    pub fn kernel_read_only(source: impl Into<PathBuf>, target: impl Into<PathBuf>) -> Self {
        Self::new(source, target, MountAccess::ReadOnly, MountKind::KernelFs)
    }

    fn new(
        source: impl Into<PathBuf>,
        target: impl Into<PathBuf>,
        access: MountAccess,
        kind: MountKind,
    ) -> Self {
        Self {
            source: source.into(),
            target: target.into(),
            access,
            kind,
        }
    }

    pub fn source(&self) -> &Path {
        &self.source
    }

    pub fn target(&self) -> &Path {
        &self.target
    }

    pub fn access(&self) -> MountAccess {
        self.access
    }

    pub fn kind(&self) -> MountKind {
        self.kind
    }
}

/// The validated host identity, workspace, and base sandbox environment.
///
/// Agent policy and host provisioning build on this context before the final
/// [`Session`] is assembled. This keeps workspace validation and the base
/// environment in one place while leaving runtime-specific paths out of the
/// agent layer.
#[derive(Clone)]
pub struct SessionContext {
    workspace: PathBuf,
    home: PathBuf,
    environment: BTreeMap<String, OsString>,
}

impl SessionContext {
    pub fn prepare(cwd: &Path, host: &HostEnvironment, euid: u32) -> Result<Self, Error> {
        ensure_not_root(euid)?;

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
            environment,
        })
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn environment(&self) -> &BTreeMap<String, OsString> {
        &self.environment
    }

    /// Build the final resolved launch. Environment additions override the
    /// base environment; mounts are validated, canonicalized, and ordered so
    /// narrower targets always follow their parents.
    pub fn into_session(
        self,
        command: Vec<OsString>,
        environment_additions: BTreeMap<String, OsString>,
        mounts: Vec<BindMount>,
    ) -> Result<Session, Error> {
        self.into_session_with_ipc(command, environment_additions, mounts, IpcPolicy::Private)
    }

    /// Build a resolved launch with an explicit IPC policy. Only host graphics
    /// provisioning may select [`IpcPolicy::SharedForX11`].
    pub fn into_session_with_ipc(
        self,
        command: Vec<OsString>,
        environment_additions: BTreeMap<String, OsString>,
        mut mounts: Vec<BindMount>,
        ipc_policy: IpcPolicy,
    ) -> Result<Session, Error> {
        if command.is_empty() || command[0].is_empty() {
            return Err(Error::usage("no command was given"));
        }
        validate_mounts(&self.workspace, &self.home, &mut mounts)?;

        let mut environment = self.environment;
        for (name, value) in environment_additions {
            if name.is_empty() || name.contains('=') {
                return Err(Error::refused(format!(
                    "invalid environment variable name '{name}'"
                )));
            }
            environment.insert(name, value);
        }

        Ok(Session {
            workspace: self.workspace,
            home: self.home,
            command,
            environment,
            mounts,
            ipc_policy,
        })
    }
}

/// A validated sandbox session. It deliberately contains no backend-specific
/// information: backends receive these paths, environment values, and argv.
#[derive(Clone)]
pub struct Session {
    workspace: PathBuf,
    home: PathBuf,
    command: Vec<OsString>,
    environment: BTreeMap<String, OsString>,
    mounts: Vec<BindMount>,
    ipc_policy: IpcPolicy,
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
        SessionContext::prepare(cwd, host, euid)?.into_session(command, BTreeMap::new(), Vec::new())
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

    pub fn mounts(&self) -> &[BindMount] {
        &self.mounts
    }

    pub fn ipc_policy(&self) -> IpcPolicy {
        self.ipc_policy
    }
}

/// Refuse to wrap an agent when rustwrap itself has root authority.
pub fn ensure_not_root(euid: u32) -> Result<(), Error> {
    if euid == 0 {
        Err(Error::refused(
            "refusing to run as root (effective UID 0); run rw as an unprivileged user",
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

/// Validate extra host file access before it reaches a backend.
///
/// This rejects targets that would replace the synthetic home (or a parent of
/// it), overlap the workspace, duplicate another target, or expose special
/// files. Sources are canonicalized. The Bubblewrap backend additionally
/// rejects targets that collide with its managed base filesystems.
fn validate_mounts(workspace: &Path, home: &Path, mounts: &mut [BindMount]) -> Result<(), Error> {
    let mut targets = BTreeSet::new();
    for mount in mounts.iter_mut() {
        if !is_clean_absolute(&mount.source) {
            return Err(Error::refused(format!(
                "mount source '{}' must be an absolute path without parent components",
                mount.source.display()
            )));
        }
        if !is_clean_absolute(&mount.target) {
            return Err(Error::refused(format!(
                "mount target '{}' must be an absolute path without parent components",
                mount.target.display()
            )));
        }
        if mount.source == Path::new("/") {
            return Err(Error::refused(
                "refusing to mount the host filesystem root into the sandbox",
            ));
        }
        let source = fs::canonicalize(&mount.source).map_err(|error| {
            Error::refused(format!(
                "mount source '{}' is not accessible: {error}",
                mount.source.display()
            ))
        })?;
        let metadata = fs::metadata(&source).map_err(|error| {
            Error::refused(format!(
                "cannot inspect mount source '{}': {error}",
                source.display()
            ))
        })?;

        let target = &mount.target;
        if target == Path::new("/") {
            return Err(Error::refused(
                "refusing to mount extra file access over the sandbox root",
            ));
        }
        if home.starts_with(target) {
            return Err(Error::refused(format!(
                "refusing to mount '{}' because it would replace or contain the sandbox home '{}'",
                target.display(),
                home.display()
            )));
        }
        if target.starts_with(workspace) || workspace.starts_with(target) {
            return Err(Error::refused(format!(
                "refusing to mount '{}' because it overlaps the workspace '{}'",
                target.display(),
                workspace.display()
            )));
        }
        if !targets.insert(target.clone()) {
            return Err(Error::refused(format!(
                "refusing to mount two sources at the same target '{}'",
                target.display()
            )));
        }

        match mount.kind {
            MountKind::Path => {
                if !metadata.is_dir() && !metadata.is_file() {
                    return Err(Error::refused(format!(
                        "mount source '{}' must be a regular file or directory",
                        source.display()
                    )));
                }
            }
            MountKind::Device => {
                if mount.access != MountAccess::ReadWrite {
                    return Err(Error::refused(format!(
                        "device mount '{}' must use read-write device access",
                        target.display()
                    )));
                }
                if !metadata.file_type().is_char_device() {
                    return Err(Error::refused(format!(
                        "device mount source '{}' is not a character device",
                        source.display()
                    )));
                }
                if !is_graphics_device_target(target) {
                    return Err(Error::refused(format!(
                        "device mount target '{}' is not an approved GPU device node",
                        target.display()
                    )));
                }
            }
            MountKind::Socket => {
                if mount.access != MountAccess::ReadOnly {
                    return Err(Error::refused(format!(
                        "display socket '{}' must be exposed read-only",
                        target.display()
                    )));
                }
                if mount.source != *target {
                    return Err(Error::refused(format!(
                        "display socket must be exposed at its original path (source '{}', target \
                         '{}')",
                        mount.source.display(),
                        target.display(),
                    )));
                }
                if !is_display_socket_path(&mount.source) || !is_display_socket_path(target) {
                    return Err(Error::refused(format!(
                        "socket mount '{}' is not an X11 or Wayland display socket path",
                        target.display()
                    )));
                }
                if !metadata.file_type().is_socket() {
                    return Err(Error::refused(format!(
                        "socket mount source '{}' is not a Unix socket",
                        source.display()
                    )));
                }
                let original_metadata = fs::symlink_metadata(&mount.source).map_err(|error| {
                    Error::refused(format!(
                        "cannot inspect socket mount source '{}': {error}",
                        mount.source.display()
                    ))
                })?;
                if !original_metadata.file_type().is_socket() {
                    return Err(Error::refused(format!(
                        "socket mount source '{}' must itself be a Unix socket, not a symlink",
                        mount.source.display()
                    )));
                }
                if target == Path::new("/tmp")
                    || SANDBOX_RESERVED_ROOTS
                        .iter()
                        .any(|root| target.starts_with(root))
                {
                    return Err(Error::refused(format!(
                        "socket mount target '{}' is not an approved display socket path",
                        target.display()
                    )));
                }
            }
            MountKind::KernelFs => {
                if mount.access != MountAccess::ReadOnly {
                    return Err(Error::refused(format!(
                        "sysfs mount '{}' must be read-only",
                        target.display()
                    )));
                }
                if target != Path::new("/sys") || source != Path::new("/sys") {
                    return Err(Error::refused(format!(
                        "kernel filesystem mount must expose only the host /sys tree read-only \
                         (got '{}' -> '{}')",
                        source.display(),
                        target.display()
                    )));
                }
                if !metadata.is_dir() {
                    return Err(Error::refused(format!(
                        "sysfs source '{}' is not a directory",
                        source.display()
                    )));
                }
            }
        }

        mount.source = if mount.kind == MountKind::Socket {
            // Keep the original display path for backends to re-check; the
            // canonical source is only used for validation above.
            mount.target.clone()
        } else {
            source
        };
    }

    mounts.sort_by(|left, right| {
        left.target
            .components()
            .count()
            .cmp(&right.target.components().count())
            .then_with(|| left.target.cmp(&right.target))
    });
    Ok(())
}

/// The only host device nodes graphics provisioning may expose. Device mounts
/// are read-write, so this list is deliberately much narrower than all of
/// `/dev`.
pub(crate) fn is_graphics_device_target(target: &Path) -> bool {
    let Some(parent) = target.parent() else {
        return false;
    };
    let Some(name) = target.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    if parent == Path::new("/dev/dri") {
        return has_numeric_suffix(name, "card")
            || has_numeric_suffix(name, "renderD")
            || has_numeric_suffix(name, "controlD");
    }
    if parent == Path::new("/dev/nvidia-caps") {
        return has_numeric_suffix(name, "nvidia-cap");
    }
    if parent != Path::new("/dev") {
        return false;
    }
    matches!(
        name,
        "nvidiactl" | "nvidia-modeset" | "nvidia-uvm" | "nvidia-uvm-tools"
    ) || has_numeric_suffix(name, "nvidia")
}

fn has_numeric_suffix(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// The only socket shapes graphics provisioning may expose. X11 sockets use
/// the fixed `/tmp/.X11-unix/X<digits>` naming. Wayland sockets must use the
/// conventional `wayland-<nonempty>` basename, even when WAYLAND_DISPLAY is an
/// absolute path. Custom Wayland names are deliberately unsupported because
/// the wrapper cannot distinguish them from arbitrary runtime-service sockets.
pub(crate) fn is_display_socket_path(path: &Path) -> bool {
    if !is_clean_absolute(path) {
        return false;
    }
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    if path.parent() == Some(Path::new("/tmp/.X11-unix")) && has_numeric_suffix(name, "X") {
        return true;
    }
    name.strip_prefix("wayland-")
        .is_some_and(|suffix| !suffix.is_empty())
}

fn is_clean_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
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

    #[test]
    fn host_environment_capture_forwards_only_dsh_and_runtime_values() {
        let values = BTreeMap::from([
            ("HOME", "/home/test"),
            ("PATH", "/usr/bin:/bin"),
            ("XDG_STATE_HOME", "/home/test/.state"),
            ("DSH_HOME", "/home/test/.dsh"),
            ("DSH_AGENTS_HOME", "/home/test/.agents"),
            ("NPM_CONFIG_CACHE", "/home/test/.npm"),
            ("CARGO_HOME", "/home/test/.cargo"),
            ("RUSTUP_HOME", "/home/test/.rustup"),
            ("DISPLAY", ":99"),
            ("WAYLAND_DISPLAY", "wayland-test"),
            ("XAUTHORITY", "/run/user/1000/xauth-test"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("DEEPSEEK_API_KEY", "secret-key"),
            ("DEEPSEEK_BASE_URL", "https://api.invalid"),
            ("HTTPS_PROXY", "http://proxy.invalid"),
            ("http_proxy", "http://lower-proxy.invalid"),
            ("NO_PROXY", "localhost"),
            ("DEEPSEEK_SEARCH_BASE_URL", ""),
            ("DSH_PERMISSION_MODE", "workspace-write"),
            ("UNRELATED_TOKEN", "must-not-forward"),
            ("AWS_SECRET_ACCESS_KEY", "must-not-forward"),
        ]);
        let host =
            HostEnvironment::capture(|name| values.get(name).map(|value| OsString::from(*value)));

        assert_eq!(host.home.as_deref(), Some(OsStr::new("/home/test")));
        assert_eq!(host.path.as_deref(), Some(OsStr::new("/usr/bin:/bin")));
        assert_eq!(
            host.xdg_state_home.as_deref(),
            Some(OsStr::new("/home/test/.state"))
        );
        assert_eq!(
            host.dsh_home.as_deref(),
            Some(OsStr::new("/home/test/.dsh"))
        );
        assert_eq!(
            host.dsh_agents_home.as_deref(),
            Some(OsStr::new("/home/test/.agents"))
        );
        assert_eq!(
            host.npm_cache.as_deref(),
            Some(OsStr::new("/home/test/.npm"))
        );
        assert_eq!(
            host.cargo_home.as_deref(),
            Some(OsStr::new("/home/test/.cargo"))
        );
        assert_eq!(
            host.rustup_home.as_deref(),
            Some(OsStr::new("/home/test/.rustup"))
        );
        assert_eq!(host.display.as_deref(), Some(OsStr::new(":99")));
        assert_eq!(
            host.wayland_display.as_deref(),
            Some(OsStr::new("wayland-test"))
        );
        assert_eq!(
            host.xauthority.as_deref(),
            Some(OsStr::new("/run/user/1000/xauth-test"))
        );
        assert_eq!(
            host.xdg_runtime_dir.as_deref(),
            Some(OsStr::new("/run/user/1000"))
        );
        assert_eq!(host.dsh_env.len(), 5);
        assert_eq!(host.dsh_env.get("DEEPSEEK_API_KEY").unwrap(), "secret-key");
        assert_eq!(
            host.dsh_env.get("DEEPSEEK_BASE_URL").unwrap(),
            "https://api.invalid"
        );
        assert_eq!(
            host.dsh_env.get("HTTPS_PROXY").unwrap(),
            "http://proxy.invalid"
        );
        assert_eq!(
            host.dsh_env.get("http_proxy").unwrap(),
            "http://lower-proxy.invalid"
        );
        assert_eq!(host.dsh_env.get("NO_PROXY").unwrap(), "localhost");
        assert!(!host.dsh_env.contains_key("DEEPSEEK_SEARCH_BASE_URL"));
        assert!(!host.dsh_env.contains_key("DSH_PERMISSION_MODE"));
        assert!(!host.dsh_env.contains_key("CARGO_HOME"));
        assert!(!host.dsh_env.contains_key("RUSTUP_HOME"));
        assert!(!host.dsh_env.contains_key("NPM_CONFIG_CACHE"));
        assert!(!host.dsh_env.contains_key("UNRELATED_TOKEN"));
        assert!(!host.dsh_env.contains_key("AWS_SECRET_ACCESS_KEY"));
    }

    #[test]
    fn resolved_session_merges_environment_and_orders_extra_mounts() {
        let directory = TestDir::new("session-mounts");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let source_a = directory.dir("source-a");
        let source_b = directory.dir("source-b");
        let host = host_environment(&home);
        let context = SessionContext::prepare(&workspace, &host, 1000).unwrap();

        let parent = home.join("a");
        let child = parent.join("b");
        let mounts = vec![
            BindMount::read_write(&source_b, &child),
            BindMount::read_only(&source_a, &parent),
        ];
        let additions = BTreeMap::from([
            ("DSH_HOME".to_owned(), home.join(".dsh").into_os_string()),
            ("TERM".to_owned(), OsString::from("xterm-test")),
        ]);
        let session = context
            .into_session(
                vec![OsString::from("node"), OsString::from("entry.js")],
                additions,
                mounts,
            )
            .unwrap();

        assert_eq!(
            session
                .mounts()
                .iter()
                .map(|m| m.target())
                .collect::<Vec<_>>(),
            vec![parent.as_path(), child.as_path()]
        );
        assert_eq!(session.mounts()[0].access(), MountAccess::ReadOnly);
        assert_eq!(session.mounts()[1].access(), MountAccess::ReadWrite);
        assert_eq!(
            session.mounts()[0].source(),
            fs::canonicalize(&source_a).unwrap()
        );
        assert_eq!(
            session.mounts()[1].source(),
            fs::canonicalize(&source_b).unwrap()
        );
        assert_eq!(session.environment().get("TERM").unwrap(), "xterm-test");
        assert_eq!(
            session.environment().get("DSH_HOME").unwrap(),
            home.join(".dsh").as_os_str()
        );
        assert_eq!(session.environment().get("PATH").unwrap(), SANDBOX_PATH);
        assert_eq!(session.command(), ["node", "entry.js"].map(OsString::from));
    }

    #[test]
    fn base_sessions_do_not_forward_display_environment() {
        let directory = TestDir::new("session-display-env");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let mut host = host_environment(&home);
        host.display = Some(OsString::from(":99"));
        host.wayland_display = Some(OsString::from("wayland-test"));
        host.xauthority = Some(OsString::from("/run/user/1000/xauth-test"));
        host.xdg_runtime_dir = Some(OsString::from("/run/user/1000"));

        let session = Session::prepare(vec![OsString::from("true")], &workspace, &host, 1000)
            .expect("session should be built");
        for name in [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XAUTHORITY",
            "XDG_RUNTIME_DIR",
        ] {
            assert!(
                !session.environment().contains_key(name),
                "{name} leaked without --graphics"
            );
        }
    }

    #[test]
    fn private_ipc_is_the_default_and_can_be_selected_explicitly() {
        let directory = TestDir::new("session-ipc");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let host = host_environment(&home);
        let context = SessionContext::prepare(&workspace, &host, 1000).unwrap();
        let session = context
            .clone()
            .into_session(vec![OsString::from("true")], BTreeMap::new(), Vec::new())
            .unwrap();
        assert_eq!(session.ipc_policy(), IpcPolicy::Private);

        let session = context
            .into_session_with_ipc(
                vec![OsString::from("true")],
                BTreeMap::new(),
                Vec::new(),
                IpcPolicy::SharedForX11,
            )
            .unwrap();
        assert_eq!(session.ipc_policy(), IpcPolicy::SharedForX11);
    }

    #[test]
    fn typed_graphics_mounts_are_checked_by_source_and_target() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;

        let directory = TestDir::new("session-graphics-mounts");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let host = host_environment(&home);
        let socket_path = directory.path().join("wayland-test");
        let _listener = UnixListener::bind(&socket_path).unwrap();
        let docker_socket = directory.path().join("docker.sock");
        let _docker_listener = UnixListener::bind(&docker_socket).unwrap();
        let regular_file = directory.path().join("wayland-regular");
        fs::write(&regular_file, "not a socket").unwrap();
        let socket_link = directory.path().join("wayland-link");
        symlink(&socket_path, &socket_link).unwrap();

        let accepts = |mount: BindMount| {
            SessionContext::prepare(&workspace, &host, 1000)
                .unwrap()
                .into_session(vec![OsString::from("true")], BTreeMap::new(), vec![mount])
                .is_ok()
        };

        assert!(accepts(BindMount::device("/dev/null", "/dev/dri/card0")));
        assert!(accepts(BindMount::device(
            "/dev/null",
            "/dev/nvidia-caps/nvidia-cap1"
        )));
        assert!(accepts(BindMount::socket(&socket_path, &socket_path)));
        if Path::new("/sys").is_dir() {
            assert!(accepts(BindMount::kernel_read_only("/sys", "/sys")));
        }

        for mount in [
            BindMount::device("/dev/null", "/dev/shm/evil"),
            BindMount::device("/dev/null", "/dev/input/event0"),
            BindMount::device("/dev/null", "/dev/dri"),
            BindMount::device("/dev/null", "/dev/null"),
            BindMount::device("/etc/hosts", "/dev/dri/card0"),
            BindMount::socket(&docker_socket, &docker_socket),
            BindMount::socket(&regular_file, &regular_file),
            BindMount::socket(&socket_link, &socket_link),
            BindMount::socket(&socket_path, Path::new("/run")),
            BindMount::socket(&socket_path, Path::new("/dev/shm/socket")),
            BindMount::socket(&socket_path, Path::new("/tmp/.X11-unix/X9")),
            BindMount::kernel_read_only("/etc", "/sys"),
            BindMount::kernel_read_only("/sys", "/sys/class"),
        ] {
            assert!(!accepts(mount), "unsafe graphics mount should be rejected");
        }

        let rejected = SessionContext::prepare(&workspace, &host, 1000)
            .unwrap()
            .into_session(
                vec![OsString::from("true")],
                BTreeMap::new(),
                vec![BindMount::new(
                    "/dev/null",
                    "/dev/nvidia0",
                    MountAccess::ReadOnly,
                    MountKind::Device,
                )],
            );
        assert!(
            rejected.is_err(),
            "read-only device mounts must be rejected"
        );
    }

    #[test]
    fn display_socket_paths_are_limited_to_conventional_display_names() {
        for path in [
            "/tmp/.X11-unix/X0",
            "/tmp/.X11-unix/X123",
            "/run/user/1000/wayland-0",
            "/run/user/1000/wayland-test",
            "/tmp/wayland-custom",
        ] {
            assert!(
                is_display_socket_path(Path::new(path)),
                "{path} should be a display socket path"
            );
        }
        for path in [
            "/run/docker.sock",
            "/run/user/1000/docker.sock",
            "/run/user/1000/ssh-agent.sock",
            "/run/user/1000/bus",
            "/run/user/1000/pipewire-0",
            "/run/user/1000/custom-display",
            "/run/user/1000/wayland-",
            "/run/user/1000/wayland-1/../wayland-2",
            "/tmp/.X11-unix/X",
            "/tmp/.X11-unix/Xabc",
            "wayland-1",
        ] {
            assert!(
                !is_display_socket_path(Path::new(path)),
                "{path} should not be a display socket path"
            );
        }
    }

    #[test]
    fn mount_validation_rejects_home_workspace_and_source_escapes() {
        let directory = TestDir::new("session-mount-guard");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let source = directory.dir("source");
        let other_source = directory.dir("other-source");
        let inside_workspace = workspace.join("inside");
        fs::create_dir_all(&inside_workspace).unwrap();
        let host = host_environment(&home);

        let reject = |mounts: Vec<BindMount>| {
            SessionContext::prepare(&workspace, &host, 1000)
                .unwrap()
                .into_session(vec![OsString::from("true")], BTreeMap::new(), mounts)
                .is_err()
        };

        assert!(reject(vec![BindMount::read_only(&source, &home)]));
        assert!(reject(vec![BindMount::read_only(
            &source,
            home.parent().unwrap()
        )]));
        assert!(reject(vec![BindMount::read_only(&source, &workspace)]));
        assert!(reject(vec![BindMount::read_only(
            &source,
            inside_workspace
        )]));
        assert!(reject(vec![BindMount::read_only(&source, Path::new("/"))]));
        assert!(reject(vec![BindMount::read_only("/", home.join("a"))]));
        assert!(reject(vec![BindMount::read_only(
            directory.path().join("missing"),
            home.join("a")
        )]));
        assert!(reject(vec![
            BindMount::read_only(&source, home.join("a")),
            BindMount::read_only(&other_source, home.join("a"))
        ]));
        assert!(reject(vec![BindMount::read_only(
            &source,
            home.join("a/../b")
        )]));
    }
}
