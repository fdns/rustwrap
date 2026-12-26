use crate::host::paths::{
    ExecutableLookup, find_executable_on_path, is_safe_mount_root, path_entry_is_usable,
};
use crate::session::{BindMount, HostEnvironment, SessionContext};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

const CARGO: &str = "cargo";
const RUSTC: &str = "rustc";
const CARGO_HOME_DIR: &str = ".cargo";
const RUSTUP_HOME_DIR: &str = ".rustup";
const BIN_DIR: &str = "bin";
const GIT_CONFIG_FILE: &str = ".gitconfig";
const XDG_GIT_CONFIG_FILE: &str = ".config/git/config";

/// Paths already present in the base sandbox filesystem.
const SYSTEM_ROOTS: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib64"];

/// Paths owned by the sandbox backend. Extra mounts may not target these.
const RESERVED_SANDBOX_ROOTS: &[&str] = &[
    "/usr", "/etc", "/proc", "/dev", "/sys", "/bin", "/sbin", "/lib", "/lib64",
];

/// Host-provisioned Rust runtime and optional host Git identity files.
#[derive(Default)]
pub struct RustProvision {
    environment: BTreeMap<String, OsString>,
    path_entries: Vec<PathBuf>,
    mounts: Vec<BindMount>,
    warnings: Vec<String>,
    rust_available: bool,
}

impl RustProvision {
    pub fn environment(&self) -> &BTreeMap<String, OsString> {
        &self.environment
    }

    pub fn path_entries(&self) -> &[PathBuf] {
        &self.path_entries
    }

    pub fn mounts(&self) -> &[BindMount] {
        &self.mounts
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn available(&self) -> bool {
        self.rust_available
    }

    pub fn into_parts(
        self,
    ) -> (
        BTreeMap<String, OsString>,
        Vec<PathBuf>,
        Vec<BindMount>,
        Vec<String>,
    ) {
        (
            self.environment,
            self.path_entries,
            self.mounts,
            self.warnings,
        )
    }

    fn warn(&mut self, message: impl Into<String>) {
        self.warnings.push(message.into());
    }

    fn add_path_entry(&mut self, path: &Path) {
        if !path_entry_is_usable(path) {
            self.warn(format!(
                "ignoring Rust PATH entry '{}' because it cannot be represented in PATH",
                path.display()
            ));
            return;
        }
        if !self.path_entries.iter().any(|entry| entry == path) {
            self.path_entries.push(path.to_path_buf());
        }
    }

    fn add_mount(&mut self, mount: BindMount) -> bool {
        if self
            .mounts
            .iter()
            .any(|existing| existing.target() == mount.target())
        {
            return false;
        }
        self.mounts.push(mount);
        true
    }

    fn merge(&mut self, other: RustProvision) {
        self.rust_available |= other.rust_available;
        self.environment.extend(other.environment);
        for path in other.path_entries {
            if !self.path_entries.contains(&path) {
                self.path_entries.push(path);
            }
        }
        for mount in other.mounts {
            if !self.add_mount(mount) {
                self.warn("ignoring a duplicate Rust mount target while combining provisioning");
            }
        }
        self.warnings.extend(other.warnings);
    }
}

/// Discover the host Rust environment and Git identity files.
///
/// Missing or incomplete Rust never fails the session: it produces warnings
/// and leaves the session usable. Git configuration is still mounted when
/// present.
pub fn provision(host: &HostEnvironment, context: &SessionContext) -> RustProvision {
    let system_roots = SYSTEM_ROOTS.iter().map(PathBuf::from).collect::<Vec<_>>();
    provision_with_system_roots(host, context, &system_roots)
}

fn provision_with_system_roots(
    host: &HostEnvironment,
    context: &SessionContext,
    system_roots: &[PathBuf],
) -> RustProvision {
    let mut result = RustProvision::default();
    provision_git_config(context, system_roots, &mut result);

    let mut rust = RustProvision::default();
    if plan_rust(host, context, system_roots, &mut rust) {
        rust.rust_available = true;
        result.merge(rust);
    } else {
        // Do not expose a partially configured Rust runtime. Keep the
        // diagnostics for the caller, but discard paths/mounts/environment.
        result.warnings.extend(rust.warnings);
    }
    result
}

fn provision_git_config(
    context: &SessionContext,
    system_roots: &[PathBuf],
    result: &mut RustProvision,
) {
    let home = context.home();
    for target in [home.join(GIT_CONFIG_FILE), home.join(XDG_GIT_CONFIG_FILE)] {
        let metadata = match fs::metadata(&target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                result.warn(format!(
                    "cannot inspect host Git config '{}': {error}",
                    target.display()
                ));
                continue;
            }
        };
        if !metadata.is_file() {
            continue;
        }
        if !mount_target_allowed(&target, home, context.workspace(), system_roots) {
            result.warn(format!(
                "host Git config '{}' overlaps a sandbox path and was not exposed",
                target.display()
            ));
            continue;
        }
        let source = match fs::canonicalize(&target) {
            Ok(source) => source,
            Err(error) => {
                result.warn(format!(
                    "cannot resolve host Git config '{}': {error}",
                    target.display()
                ));
                continue;
            }
        };
        if !result.add_mount(BindMount::read_only(source, target)) {
            result.warn("ignoring a duplicate Git config mount target while provisioning Rust");
        }
    }
}

fn plan_rust(
    host: &HostEnvironment,
    context: &SessionContext,
    system_roots: &[PathBuf],
    rust: &mut RustProvision,
) -> bool {
    let home = context.home();
    let workspace = context.workspace();

    let cargo_home_hint = effective_home(host.cargo_home.as_deref(), home, CARGO_HOME_DIR);
    let rustup_home_hint = effective_home(host.rustup_home.as_deref(), home, RUSTUP_HOME_DIR);

    let cargo_fallbacks = [cargo_home_hint.join(BIN_DIR).join(CARGO)];
    let cargo = match locate_tool(CARGO, host.path.as_deref(), workspace, &cargo_fallbacks) {
        ExecutableLookup::Found(path) => path,
        ExecutableLookup::OnlyInWorkspace => {
            rust.warn(format!(
                "Rust is unavailable: found '{CARGO}' only inside the workspace; continuing \
                 without Rust"
            ));
            return false;
        }
        ExecutableLookup::Missing => {
            rust.warn(format!(
                "Rust is unavailable: could not find '{CARGO}' on the host PATH; continuing \
                 without Rust"
            ));
            return false;
        }
    };

    let is_shim = is_rustup_shim(&cargo);
    let rustup_home = existing_directory(&rustup_home_hint);
    if is_shim && !rustup_home.as_deref().is_some_and(has_installed_toolchain) {
        rust.warn(format!(
            "Rust is incomplete: '{CARGO}' is a rustup shim but RUSTUP_HOME '{}' has no \
             installed toolchain; continuing without Rust",
            rustup_home_hint.display()
        ));
        return false;
    }

    if let Some(rustup) = &rustup_home {
        let exposed = if is_under_any(rustup, system_roots) {
            true
        } else {
            can_expose_directory(rustup, home, workspace, system_roots)
                && rust.add_mount(BindMount::read_only(rustup, rustup))
        };
        if exposed {
            rust.environment
                .insert("RUSTUP_HOME".to_owned(), rustup.as_os_str().to_os_string());
        } else if is_shim {
            rust.warn(format!(
                "Rust is unavailable: RUSTUP_HOME '{}' cannot be exposed read-only; continuing \
                 without Rust",
                rustup.display()
            ));
            return false;
        }
    }

    let cargo_home = existing_directory(&cargo_home_hint);
    let mut shared_cargo_home = None;
    match &cargo_home {
        Some(cargo_home) => {
            if is_under_any(cargo_home, system_roots) {
                rust.warn(format!(
                    "Host Cargo home '{}' is part of the read-only base filesystem and cannot be \
                     shared read-write; Cargo will use a non-persistent home inside the sandbox",
                    cargo_home.display()
                ));
            } else if !can_expose_directory(cargo_home, home, workspace, system_roots) {
                rust.warn(format!(
                    "Host Cargo home '{}' cannot be shared read-write; Cargo will use a \
                     non-persistent home inside the sandbox",
                    cargo_home.display()
                ));
            } else if rust.add_mount(BindMount::read_write(cargo_home, cargo_home)) {
                rust.environment.insert(
                    "CARGO_HOME".to_owned(),
                    cargo_home.as_os_str().to_os_string(),
                );
                shared_cargo_home = Some(cargo_home.clone());
            } else {
                rust.warn(format!(
                    "Host Cargo home '{}' could not be mounted because its target is already \
                     used; Cargo will use a non-persistent home inside the sandbox",
                    cargo_home.display()
                ));
            }
        }
        None => {
            rust.warn(format!(
                "Host Cargo home '{}' does not exist; Cargo will use a non-persistent home \
                 inside the sandbox",
                cargo_home_hint.display()
            ));
        }
    }

    if !ensure_tool_access(&cargo, rust, system_roots, home, workspace) {
        rust.warn(format!(
            "Rust is unavailable: '{CARGO}' at '{}' cannot be exposed without exposing the \
             sandbox home or workspace; continuing without Rust",
            cargo.display()
        ));
        return false;
    }
    add_executable_path(rust, &cargo);

    let mut rustc_fallbacks = Vec::new();
    if let Some(parent) = cargo.parent() {
        rustc_fallbacks.push(parent.join(RUSTC));
    }
    if let Some(cargo_home) = &shared_cargo_home {
        rustc_fallbacks.push(cargo_home.join(BIN_DIR).join(RUSTC));
    }
    match locate_tool(RUSTC, host.path.as_deref(), workspace, &rustc_fallbacks) {
        ExecutableLookup::Found(rustc) => {
            if ensure_tool_access(&rustc, rust, system_roots, home, workspace) {
                add_executable_path(rust, &rustc);
            } else {
                rust.warn(format!(
                    "Rust is incomplete: '{RUSTC}' at '{}' cannot be exposed; cargo builds may \
                     fail",
                    rustc.display()
                ));
            }
        }
        ExecutableLookup::OnlyInWorkspace => {
            rust.warn(format!(
                "Rust is incomplete: found '{RUSTC}' only inside the workspace; cargo builds may \
                 fail"
            ));
        }
        ExecutableLookup::Missing => {
            rust.warn(format!(
                "Rust is incomplete: '{RUSTC}' was not found; cargo builds may fail"
            ));
        }
    }

    if let Some(cargo_home) = &shared_cargo_home {
        let bin = cargo_home.join(BIN_DIR);
        if bin.is_dir() {
            rust.add_path_entry(&bin);
        }
    }

    true
}

fn effective_home(value: Option<&OsStr>, home: &Path, default_directory: &str) -> PathBuf {
    match value {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            if path.is_absolute() {
                path
            } else {
                home.join(default_directory)
            }
        }
        _ => home.join(default_directory),
    }
}

fn existing_directory(path: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(path).ok()?;
    fs::metadata(&canonical)
        .ok()
        .filter(|metadata| metadata.is_dir())
        .map(|_| canonical)
}

fn locate_tool(
    name: &str,
    path: Option<&OsStr>,
    workspace: &Path,
    fallbacks: &[PathBuf],
) -> ExecutableLookup {
    let mut only_in_workspace = false;
    if let Some(path) = path {
        match find_executable_on_path(name, path, workspace) {
            ExecutableLookup::Found(path) => return ExecutableLookup::Found(path),
            ExecutableLookup::OnlyInWorkspace => only_in_workspace = true,
            ExecutableLookup::Missing => {}
        }
    }

    for fallback in fallbacks {
        if let Some(path) = safe_executable(fallback, workspace) {
            return ExecutableLookup::Found(path);
        }
    }
    if only_in_workspace {
        ExecutableLookup::OnlyInWorkspace
    } else {
        ExecutableLookup::Missing
    }
}

fn safe_executable(candidate: &Path, workspace: &Path) -> Option<PathBuf> {
    if candidate.starts_with(workspace) {
        return None;
    }
    let metadata = fs::metadata(candidate).ok()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return None;
    }
    let canonical = fs::canonicalize(candidate).ok()?;
    if canonical.starts_with(workspace) {
        return None;
    }
    Some(canonical)
}

fn is_rustup_shim(cargo: &Path) -> bool {
    let Ok(canonical) = fs::canonicalize(cargo) else {
        return false;
    };
    if canonical.file_name() == Some(OsStr::new("rustup")) {
        return true;
    }
    let Ok(cargo_metadata) = fs::metadata(&canonical) else {
        return false;
    };
    for directory in [cargo.parent(), canonical.parent()].into_iter().flatten() {
        let sibling = directory.join("rustup");
        if let Ok(metadata) = fs::metadata(&sibling)
            && metadata.dev() == cargo_metadata.dev()
            && metadata.ino() == cargo_metadata.ino()
        {
            return true;
        }
    }
    false
}

fn has_installed_toolchain(rustup_home: &Path) -> bool {
    fs::read_dir(rustup_home.join("toolchains"))
        .is_ok_and(|entries| entries.flatten().any(|entry| entry.path().is_dir()))
}

fn is_under_any(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

fn mount_target_allowed(
    target: &Path,
    home: &Path,
    workspace: &Path,
    system_roots: &[PathBuf],
) -> bool {
    is_safe_mount_root(target, home, workspace)
        && target != Path::new("/tmp")
        && !is_under_any(target, system_roots)
        && !RESERVED_SANDBOX_ROOTS
            .iter()
            .any(|root| target.starts_with(root))
}

fn can_expose_directory(
    path: &Path,
    home: &Path,
    workspace: &Path,
    system_roots: &[PathBuf],
) -> bool {
    path.is_dir()
        && is_safe_mount_root(path, home, workspace)
        && mount_target_allowed(path, home, workspace, system_roots)
}

fn ensure_tool_access(
    executable: &Path,
    rust: &mut RustProvision,
    system_roots: &[PathBuf],
    home: &Path,
    workspace: &Path,
) -> bool {
    if is_under_any(executable, system_roots)
        || rust
            .mounts
            .iter()
            .any(|mount| executable.starts_with(mount.target()))
    {
        return true;
    }

    let root = tool_support_root(executable);
    if !can_expose_directory(&root, home, workspace, system_roots) {
        return false;
    }
    rust.add_mount(BindMount::read_only(&root, &root))
}

fn tool_support_root(executable: &Path) -> PathBuf {
    if let Some(bin) = executable.parent()
        && bin.file_name() == Some(OsStr::new(BIN_DIR))
        && let Some(prefix) = bin.parent()
        && prefix.join("lib").join("rustlib").is_dir()
    {
        return prefix.to_path_buf();
    }
    executable
        .parent()
        .unwrap_or_else(|| Path::new("/"))
        .to_path_buf()
}

fn add_executable_path(rust: &mut RustProvision, executable: &Path) {
    if let Some(parent) = executable.parent() {
        rust.add_path_entry(parent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{MountAccess, SessionContext};
    use crate::test_support::{TestDir, host_environment};
    use std::env;
    use std::os::unix::fs::symlink;

    fn write_executable(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn create_shim_layout(cargo_home: &Path, rustup_home: &Path) -> PathBuf {
        let bin = cargo_home.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(
            rustup_home
                .join("toolchains")
                .join("stable-x86_64-unknown-linux-gnu")
                .join("bin"),
        )
        .unwrap();
        write_executable(&bin.join("rustup"));
        for tool in ["cargo", "rustc", "cargo-fmt", "cargo-clippy"] {
            symlink("rustup", bin.join(tool)).unwrap();
        }
        bin
    }

    fn create_standalone_toolchain(prefix: &Path) -> PathBuf {
        let bin = prefix.join("bin");
        fs::create_dir_all(prefix.join("lib/rustlib")).unwrap();
        write_executable(&bin.join("cargo"));
        write_executable(&bin.join("rustc"));
        bin
    }

    fn host_with_path(home: &Path, bins: &[&Path]) -> HostEnvironment {
        let mut host = host_environment(home);
        host.path = Some(env::join_paths(bins).unwrap());
        host
    }

    fn context(host: &HostEnvironment, workspace: &Path) -> SessionContext {
        SessionContext::prepare(workspace, host, 1000).expect("fixture context should be valid")
    }

    fn mount<'a>(provision: &'a RustProvision, target: &Path) -> Option<&'a BindMount> {
        provision
            .mounts()
            .iter()
            .find(|mount| mount.target() == target)
    }

    fn assert_no_broad_mounts(provision: &RustProvision, home: &Path, workspace: &Path) {
        for mount in provision.mounts() {
            assert_ne!(mount.target(), home);
            assert!(!mount.target().starts_with(workspace));
            assert!(!workspace.starts_with(mount.target()));
            assert!(!home.starts_with(mount.target()));
        }
    }

    fn warnings(provision: &RustProvision) -> String {
        provision.warnings().join("\n")
    }

    #[test]
    fn standard_rustup_layout_shares_cargo_and_keeps_rustup_read_only() {
        let directory = TestDir::new("rust-standard");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let cargo_home = home.join(".cargo");
        let rustup_home = home.join(".rustup");
        let cargo_bin = create_shim_layout(&cargo_home, &rustup_home);
        let host = host_with_path(&home, &[&cargo_bin]);
        let context = context(&host, &workspace);

        let provision = provision(&host, &context);
        assert!(provision.available());
        assert!(provision.warnings().is_empty(), "{}", warnings(&provision));

        let cargo_home = fs::canonicalize(cargo_home).unwrap();
        let rustup_home = fs::canonicalize(rustup_home).unwrap();
        let cargo_bin = fs::canonicalize(cargo_bin).unwrap();
        assert_eq!(
            provision.environment().get("CARGO_HOME").map(PathBuf::from),
            Some(cargo_home.clone())
        );
        assert_eq!(
            provision
                .environment()
                .get("RUSTUP_HOME")
                .map(PathBuf::from),
            Some(rustup_home.clone())
        );
        assert!(!provision.environment().contains_key("PATH"));
        assert_eq!(
            provision
                .environment()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["CARGO_HOME", "RUSTUP_HOME"]
        );

        let cargo_mount = mount(&provision, &cargo_home).expect("Cargo home mount");
        assert_eq!(cargo_mount.access(), MountAccess::ReadWrite);
        let rustup_mount = mount(&provision, &rustup_home).expect("Rustup home mount");
        assert_eq!(rustup_mount.access(), MountAccess::ReadOnly);
        assert_eq!(provision.mounts().len(), 2);
        assert!(provision.path_entries().contains(&cargo_bin));
        assert!(!provision.path_entries().contains(&home));
        assert_no_broad_mounts(&provision, context.home(), context.workspace());
    }

    #[test]
    fn honors_absolute_cargo_and_rustup_home_overrides() {
        let directory = TestDir::new("rust-overrides");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let cargo_home = directory.path().join("state/cargo-home");
        let rustup_home = directory.path().join("state/rustup-home");
        let cargo_bin = create_shim_layout(&cargo_home, &rustup_home);
        let mut host = host_with_path(&home, &[&cargo_bin]);
        host.cargo_home = Some(cargo_home.as_os_str().to_os_string());
        host.rustup_home = Some(rustup_home.as_os_str().to_os_string());
        let context = context(&host, &workspace);

        let provision = provision(&host, &context);
        assert!(provision.warnings().is_empty(), "{}", warnings(&provision));
        assert_eq!(
            provision.environment().get("CARGO_HOME").map(PathBuf::from),
            Some(fs::canonicalize(cargo_home).unwrap())
        );
        assert_eq!(
            provision
                .environment()
                .get("RUSTUP_HOME")
                .map(PathBuf::from),
            Some(fs::canonicalize(rustup_home).unwrap())
        );
        assert_no_broad_mounts(&provision, context.home(), context.workspace());
    }

    #[test]
    fn relative_home_overrides_fall_back_to_the_host_home_defaults() {
        let directory = TestDir::new("rust-relative-overrides");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let cargo_home = home.join(".cargo");
        let rustup_home = home.join(".rustup");
        let cargo_bin = create_shim_layout(&cargo_home, &rustup_home);
        let mut host = host_with_path(&home, &[&cargo_bin]);
        host.cargo_home = Some(OsString::from("relative-cargo"));
        host.rustup_home = Some(OsString::from("relative-rustup"));
        let context = context(&host, &workspace);

        let provision = provision(&host, &context);
        assert!(provision.warnings().is_empty(), "{}", warnings(&provision));
        assert_eq!(
            provision.environment().get("CARGO_HOME").map(PathBuf::from),
            Some(fs::canonicalize(cargo_home).unwrap())
        );
        assert_eq!(
            provision
                .environment()
                .get("RUSTUP_HOME")
                .map(PathBuf::from),
            Some(fs::canonicalize(rustup_home).unwrap())
        );
    }

    #[test]
    fn cargo_outside_the_active_cargo_home_is_exposed_read_only() {
        let directory = TestDir::new("rust-external-cargo");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let active_cargo_home = directory.dir("active-cargo-home");
        let rustup_home = home.join(".rustup");
        let external_cargo_home = directory.dir("external-cargo-home");
        let cargo_bin = create_shim_layout(&external_cargo_home, &rustup_home);
        fs::write(external_cargo_home.join("credentials.toml"), "canary").unwrap();

        let mut host = host_with_path(&home, &[&cargo_bin]);
        host.cargo_home = Some(active_cargo_home.as_os_str().to_os_string());
        host.rustup_home = Some(rustup_home.as_os_str().to_os_string());
        let context = context(&host, &workspace);

        let provision = provision(&host, &context);
        assert!(provision.warnings().is_empty(), "{}", warnings(&provision));

        assert_eq!(
            mount(&provision, &fs::canonicalize(&active_cargo_home).unwrap())
                .expect("active Cargo home mount")
                .access(),
            MountAccess::ReadWrite
        );
        let tool_mount = mount(&provision, &fs::canonicalize(&cargo_bin).unwrap())
            .expect("external cargo bin mount");
        assert_eq!(tool_mount.access(), MountAccess::ReadOnly);
        assert!(
            mount(&provision, &fs::canonicalize(&external_cargo_home).unwrap()).is_none(),
            "the parent Cargo home must not be exposed just because it holds the cargo binary"
        );
        assert_eq!(
            provision.environment().get("CARGO_HOME").map(PathBuf::from),
            Some(fs::canonicalize(active_cargo_home).unwrap())
        );
        assert!(
            provision
                .path_entries()
                .iter()
                .any(|entry| entry.ends_with("bin"))
        );
        assert_no_broad_mounts(&provision, context.home(), context.workspace());
    }

    #[test]
    fn standalone_toolchain_root_is_mounted_as_a_whole_read_only_tree() {
        let directory = TestDir::new("rust-standalone");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let cargo_home = directory.dir("cargo-home");
        let toolchain = directory.dir("standalone-rust");
        let cargo_bin = create_standalone_toolchain(&toolchain);
        let mut host = host_with_path(&home, &[&cargo_bin]);
        host.cargo_home = Some(cargo_home.as_os_str().to_os_string());
        let context = context(&host, &workspace);

        let provision = provision(&host, &context);
        assert!(provision.warnings().is_empty(), "{}", warnings(&provision));
        let toolchain = fs::canonicalize(toolchain).unwrap();
        assert_eq!(
            mount(&provision, &toolchain)
                .expect("standalone toolchain mount")
                .access(),
            MountAccess::ReadOnly
        );
        assert!(provision.environment().contains_key("CARGO_HOME"));
        assert!(!provision.environment().contains_key("RUSTUP_HOME"));
        assert_no_broad_mounts(&provision, context.home(), context.workspace());
    }

    #[test]
    fn system_rust_root_is_covered_without_an_extra_mount() {
        let directory = TestDir::new("rust-system-root");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let fake_system = directory.dir("fake-system");
        let fake_bin = fake_system.join("bin");
        write_executable(&fake_bin.join("cargo"));
        write_executable(&fake_bin.join("rustc"));
        fs::create_dir_all(home.join(".cargo")).unwrap();
        let host = host_with_path(&home, &[&fake_bin]);
        let context = context(&host, &workspace);
        let system_roots = vec![fs::canonicalize(&fake_system).unwrap()];

        let provision = provision_with_system_roots(&host, &context, &system_roots);
        assert!(provision.warnings().is_empty(), "{}", warnings(&provision));
        assert!(provision.mounts().iter().all(|mount| {
            !mount.target().starts_with(&system_roots[0])
                && mount.target() != system_roots[0].as_path()
        }));
        assert!(provision.environment().contains_key("CARGO_HOME"));
        assert!(
            provision
                .path_entries()
                .contains(&fs::canonicalize(fake_bin).unwrap())
        );
    }

    #[test]
    fn workspace_cargo_is_not_trusted() {
        let directory = TestDir::new("rust-workspace-cargo");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let workspace_bin = workspace.join("bin");
        write_executable(&workspace_bin.join("cargo"));
        let host = host_with_path(&home, &[&workspace_bin]);
        let context = context(&host, &workspace);

        let provision = provision(&host, &context);
        assert!(!provision.available());
        assert!(provision.mounts().is_empty());
        assert!(provision.environment().is_empty());
        assert!(provision.path_entries().is_empty());
        assert!(
            warnings(&provision).contains("only inside the workspace"),
            "{}",
            warnings(&provision)
        );
    }

    #[test]
    fn exposes_only_git_identity_files_read_only() {
        let directory = TestDir::new("rust-git-config");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        fs::write(home.join(".gitconfig"), "[user]\n\tname = Test\n").unwrap();
        fs::create_dir_all(home.join(".config/git")).unwrap();
        fs::write(
            home.join(".config/git/config"),
            "[user]\n\temail = t@example.invalid\n",
        )
        .unwrap();
        fs::write(home.join(".git-credentials"), "https://example.invalid\n").unwrap();
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/id_test"), "secret").unwrap();
        let host = host_with_path(&home, &[]);
        let context = context(&host, &workspace);

        let provision = provision(&host, &context);
        let gitconfig = fs::canonicalize(home.join(".gitconfig")).unwrap();
        let xdg_config = fs::canonicalize(home.join(".config/git/config")).unwrap();
        assert_eq!(
            mount(&provision, &gitconfig)
                .expect("~/.gitconfig mount")
                .access(),
            MountAccess::ReadOnly
        );
        assert_eq!(
            mount(&provision, &xdg_config)
                .expect("XDG git config mount")
                .access(),
            MountAccess::ReadOnly
        );
        for forbidden in [
            home.join(".git-credentials"),
            home.join(".ssh"),
            home.join(".ssh/id_test"),
        ] {
            assert!(
                !provision
                    .mounts()
                    .iter()
                    .any(|mount| mount.source() == forbidden || mount.target() == forbidden),
                "unrelated Git/SSH data was mounted: {}",
                forbidden.display()
            );
        }
        assert_eq!(provision.mounts().len(), 2);
        assert!(provision.environment().is_empty());
        assert!(provision.path_entries().is_empty());
        assert_no_broad_mounts(&provision, context.home(), context.workspace());
    }

    #[test]
    fn missing_cargo_warns_and_discards_runtime_state() {
        let directory = TestDir::new("rust-missing");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let empty_bin = directory.dir("empty-bin");
        let host = host_with_path(&home, &[&empty_bin]);
        let context = context(&host, &workspace);

        let provision = provision(&host, &context);
        assert!(!provision.available());
        assert!(provision.mounts().is_empty());
        assert!(provision.environment().is_empty());
        assert!(provision.path_entries().is_empty());
        assert!(warnings(&provision).contains("Rust is unavailable"));
    }

    #[test]
    fn rustup_shim_without_a_toolchain_warns_and_discards_partial_state() {
        let directory = TestDir::new("rust-incomplete");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let cargo_home = home.join(".cargo");
        let rustup_home = home.join(".rustup");
        let cargo_bin = create_shim_layout(&cargo_home, &rustup_home);
        fs::remove_dir_all(rustup_home).unwrap();
        let host = host_with_path(&home, &[&cargo_bin]);
        let context = context(&host, &workspace);

        let provision = provision(&host, &context);
        assert!(!provision.available());
        assert!(provision.mounts().is_empty());
        assert!(provision.environment().is_empty());
        assert!(provision.path_entries().is_empty());
        assert!(
            warnings(&provision).contains("RUSTUP_HOME"),
            "{}",
            warnings(&provision)
        );
        assert!(warnings(&provision).contains("no installed toolchain"));
    }

    #[test]
    fn unavailable_cargo_home_warns_but_rust_remains_usable() {
        let directory = TestDir::new("rust-no-cargo-home");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let rustup_home = home.join(".rustup");
        let external_cargo_home = directory.dir("external-cargo-home");
        let cargo_bin = create_shim_layout(&external_cargo_home, &rustup_home);
        let host = host_with_path(&home, &[&cargo_bin]);
        let context = context(&host, &workspace);

        let provision = provision(&host, &context);
        assert!(provision.available());
        assert!(
            warnings(&provision).contains("Host Cargo home"),
            "{}",
            warnings(&provision)
        );
        assert!(!provision.environment().contains_key("CARGO_HOME"));
        assert!(provision.environment().contains_key("RUSTUP_HOME"));
        assert!(
            provision
                .path_entries()
                .iter()
                .any(|entry| entry == &fs::canonicalize(&cargo_bin).unwrap())
        );
        assert!(
            mount(&provision, &fs::canonicalize(&cargo_bin).unwrap()).is_some(),
            "the Rust proxy directory should still be exposed"
        );
    }
}
