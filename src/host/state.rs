use crate::error::Error;
use crate::host::dsh;
use crate::host::hash::sha256_hex;
use crate::session::{BindMount, HostEnvironment, SessionContext};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const SEED_VERSION: &str = "1\n";
const SEED_MARKER: &str = "seed-version";
const SEED_LOCK: &str = "seed.lock";
const PRIVATE_DSH_HOME: &str = "dsh";
const WORKSPACE_RECORD: &str = "workspace";
const CLAIM_LOCK: &str = "workspaces.lock";
const SEED_FILES: &[&str] = &[
    ".credentials.yaml",
    ".env",
    "cordis.patch.yml",
    "profiles/web/cordis.patch.yml",
    "AGENTS.md",
];
const SKILLS_DIR: &str = "skills";

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// The private DSH home mount returned to the launch orchestrator.
pub struct DshState {
    mount: BindMount,
}

impl DshState {
    pub fn into_mount(self) -> BindMount {
        self.mount
    }
}

/// Prepare the per-workspace private DSH home, seed it once from the host, and
/// return the read-write mount that exposes it as the sandbox DSH home.
pub fn prepare_dsh_state(
    host: &HostEnvironment,
    context: &SessionContext,
    sandbox_dsh_home: &Path,
) -> Result<DshState, Error> {
    let host_dsh_home = dsh::effective_host_dsh_home(host, context)?;
    let guarded_host_home = canonicalize_or_lexical(&host_dsh_home);
    guard_overlap(
        context.workspace(),
        &guarded_host_home,
        "the host DSH home",
        "rustwrap never mounts the host DSH home; use a project directory outside it.",
    )?;
    guard_overlap(
        context.workspace(),
        sandbox_dsh_home,
        "the sandbox DSH home",
        "use a project directory that does not overlap the sandbox's private DSH home.",
    )?;

    let workspace_state = prepare_workspace_state(host, context)?;
    let private_dsh_home = workspace_state.join(PRIVATE_DSH_HOME);
    make_private_dir(&private_dsh_home)?;

    let marker = workspace_state.join(SEED_MARKER);
    if !marker_is_current(&marker)? {
        let lock_path = workspace_state.join(SEED_LOCK);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .map_err(|error| {
                Error::refused(format!(
                    "cannot open the DSH seed lock '{}': {error}",
                    lock_path.display()
                ))
            })?;
        lock.lock().map_err(|error| {
            Error::refused(format!(
                "cannot lock the DSH seed lock '{}': {error}",
                lock_path.display()
            ))
        })?;

        if !marker_is_current(&marker)? {
            seed_dsh_home(&host_dsh_home, &private_dsh_home)?;
            write_private_file_atomic(&marker, SEED_VERSION.as_bytes())?;
        }
        drop(lock);
    }

    Ok(DshState {
        mount: BindMount::read_write(private_dsh_home, sandbox_dsh_home),
    })
}

/// Read-only view of the host-backed DSH state for diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DshStateInspection {
    location: PathBuf,
    initialized: bool,
    private_dsh_home: PathBuf,
    private_dsh_home_exists: bool,
    seed_current: bool,
    host_dsh_home: PathBuf,
    host_dsh_home_exists: bool,
}

impl DshStateInspection {
    pub fn location(&self) -> &Path {
        &self.location
    }

    pub fn initialized(&self) -> bool {
        self.initialized
    }

    pub fn private_dsh_home(&self) -> &Path {
        &self.private_dsh_home
    }

    pub fn private_dsh_home_exists(&self) -> bool {
        self.private_dsh_home_exists
    }

    pub fn seed_current(&self) -> bool {
        self.seed_current
    }

    pub fn host_dsh_home(&self) -> &Path {
        &self.host_dsh_home
    }

    pub fn host_dsh_home_exists(&self) -> bool {
        self.host_dsh_home_exists
    }
}

/// Locate existing per-workspace state and seed metadata without creating,
/// seeding, or locking anything.
pub fn inspect_dsh_state(
    host: &HostEnvironment,
    context: &SessionContext,
    sandbox_dsh_home: &Path,
) -> Result<DshStateInspection, Error> {
    let host_dsh_home = dsh::effective_host_dsh_home(host, context)?;
    let guarded_host_home = canonicalize_or_lexical(&host_dsh_home);
    guard_overlap(
        context.workspace(),
        &guarded_host_home,
        "the host DSH home",
        "rustwrap never mounts the host DSH home; use a project directory outside it.",
    )?;
    guard_overlap(
        context.workspace(),
        sandbox_dsh_home,
        "the sandbox DSH home",
        "use a project directory that does not overlap the sandbox's private DSH home.",
    )?;

    let state_base = state_base(host, context);
    let workspaces = state_base.join("rustwrap").join("workspaces");
    let (location, initialized) = match locate_workspace_state(&workspaces, context.workspace())? {
        WorkspaceStateLocation::Existing(path) => (path, true),
        WorkspaceStateLocation::Planned(path) => (path, false),
    };
    let private_dsh_home = location.join(PRIVATE_DSH_HOME);
    let private_dsh_home_exists = initialized
        && fs::symlink_metadata(&private_dsh_home)
            .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink());
    let seed_current = if initialized {
        marker_is_current(&location.join(SEED_MARKER))?
    } else {
        false
    };
    let host_dsh_home_exists = match fs::metadata(&host_dsh_home) {
        Ok(metadata) if metadata.is_dir() => true,
        Ok(_) => {
            return Err(Error::refused(format!(
                "host DSH home '{}' is not a directory",
                host_dsh_home.display()
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(Error::refused(format!(
                "cannot inspect host DSH home '{}': {error}",
                host_dsh_home.display()
            )));
        }
    };

    Ok(DshStateInspection {
        location,
        initialized,
        private_dsh_home,
        private_dsh_home_exists,
        seed_current,
        host_dsh_home,
        host_dsh_home_exists,
    })
}

fn canonicalize_or_lexical(path: &Path) -> PathBuf {
    if let Ok(path) = fs::canonicalize(path) {
        return path;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(parent) = fs::canonicalize(parent)
    {
        return parent.join(name);
    }
    path.to_path_buf()
}

fn guard_overlap(
    workspace: &Path,
    protected: &Path,
    description: &str,
    guidance: &str,
) -> Result<(), Error> {
    if workspace == protected
        || workspace.starts_with(protected)
        || protected.starts_with(workspace)
    {
        return Err(Error::refused(format!(
            "refusing to use '{}' as the workspace because it overlaps {description} '{}'. \
             {guidance}",
            workspace.display(),
            protected.display()
        )));
    }
    Ok(())
}

fn prepare_workspace_state(
    host: &HostEnvironment,
    context: &SessionContext,
) -> Result<PathBuf, Error> {
    let base = state_base(host, context);

    fs::create_dir_all(&base).map_err(|error| {
        Error::refused(format!(
            "cannot create the rustwrap state base '{}': {error}",
            base.display()
        ))
    })?;
    if !fs::metadata(&base).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(Error::refused(format!(
            "rustwrap state base '{}' is not a directory",
            base.display()
        )));
    }

    let rustwrap_root = base.join("rustwrap");
    make_private_dir(&rustwrap_root)?;
    let workspaces = rustwrap_root.join("workspaces");
    make_private_dir(&workspaces)?;
    claim_workspace_state(&rustwrap_root, &workspaces, context.workspace())
}

fn state_base(host: &HostEnvironment, context: &SessionContext) -> PathBuf {
    match host.xdg_state_home.clone() {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            if path.is_absolute() {
                path
            } else {
                context.home().join(".local/state")
            }
        }
        _ => context.home().join(".local/state"),
    }
}

enum WorkspaceStateLocation {
    Existing(PathBuf),
    Planned(PathBuf),
}

fn locate_workspace_state(
    workspaces: &Path,
    workspace: &Path,
) -> Result<WorkspaceStateLocation, Error> {
    let key = workspace_key(workspace);
    match fs::symlink_metadata(workspaces) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(Error::refused(format!(
                "rustwrap workspaces path '{}' exists but is not a real directory",
                workspaces.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(WorkspaceStateLocation::Planned(workspaces.join(key)));
        }
        Err(error) => {
            return Err(Error::refused(format!(
                "cannot inspect rustwrap workspaces path '{}': {error}",
                workspaces.display()
            )));
        }
    }

    for suffix in 0..=1000u32 {
        let name = if suffix == 0 {
            key.clone()
        } else {
            format!("{key}-{suffix}")
        };
        let candidate = workspaces.join(name);
        match fs::symlink_metadata(&candidate) {
            Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_dir() => {
                if workspace_record_matches(&candidate, workspace)? {
                    return Ok(WorkspaceStateLocation::Existing(candidate));
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(WorkspaceStateLocation::Planned(candidate));
            }
            Err(error) => {
                return Err(Error::refused(format!(
                    "cannot inspect workspace state directory '{}': {error}",
                    candidate.display()
                )));
            }
        }
    }
    Err(Error::refused(format!(
        "could not find a free rustwrap workspace state directory for '{}'",
        workspace.display()
    )))
}

fn claim_workspace_state(
    rustwrap_root: &Path,
    workspaces: &Path,
    workspace: &Path,
) -> Result<PathBuf, Error> {
    let key = workspace_key(workspace);
    let claim_lock = rustwrap_root.join(CLAIM_LOCK);
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&claim_lock)
        .map_err(|error| {
            Error::refused(format!(
                "cannot open the workspace state lock '{}': {error}",
                claim_lock.display()
            ))
        })?;
    lock.lock().map_err(|error| {
        Error::refused(format!(
            "cannot lock the workspace state lock '{}': {error}",
            claim_lock.display()
        ))
    })?;

    for suffix in 0..=1000u32 {
        let name = if suffix == 0 {
            key.clone()
        } else {
            format!("{key}-{suffix}")
        };
        let candidate = workspaces.join(&name);
        match fs::symlink_metadata(&candidate) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    continue;
                }
                if workspace_record_matches(&candidate, workspace)? {
                    return Ok(candidate);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if claim_new_workspace_dir(workspaces, &candidate, workspace)? {
                    return Ok(candidate);
                }
                if workspace_record_matches(&candidate, workspace)? {
                    return Ok(candidate);
                }
            }
            Err(error) => {
                return Err(Error::refused(format!(
                    "cannot inspect workspace state directory '{}': {error}",
                    candidate.display()
                )));
            }
        }
    }
    Err(Error::refused(format!(
        "could not allocate a unique rustwrap state directory for workspace '{}'",
        workspace.display()
    )))
}

fn workspace_key(workspace: &Path) -> String {
    sha256_hex(workspace.as_os_str().as_bytes())
}

fn workspace_record_matches(directory: &Path, workspace: &Path) -> Result<bool, Error> {
    let record = directory.join(WORKSPACE_RECORD);
    match fs::symlink_metadata(&record) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(Error::refused(format!(
                "cannot inspect workspace state record '{}': {error}",
                record.display()
            )));
        }
    }
    let contents = fs::read(&record).map_err(|error| {
        Error::refused(format!(
            "cannot read workspace state record '{}': {error}",
            record.display()
        ))
    })?;
    Ok(contents == workspace.as_os_str().as_bytes())
}

fn claim_new_workspace_dir(
    workspaces: &Path,
    candidate: &Path,
    workspace: &Path,
) -> Result<bool, Error> {
    let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let temporary = workspaces.join(format!(".claim-{}-{sequence}", std::process::id()));
    make_private_dir(&temporary)?;
    let result = (|| -> Result<bool, Error> {
        write_private_file_atomic(
            &temporary.join(WORKSPACE_RECORD),
            workspace.as_os_str().as_bytes(),
        )?;
        match fs::rename(&temporary, candidate) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(false),
            Err(error) => Err(Error::refused(format!(
                "cannot install workspace state directory '{}': {error}",
                candidate.display()
            ))),
        }
    })();
    if !matches!(result, Ok(true)) {
        let _ = fs::remove_dir_all(&temporary);
    }
    result
}

fn make_private_dir(path: &Path) -> Result<(), Error> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path).map_err(|error| {
                Error::refused(format!(
                    "cannot inspect private state directory '{}': {error}",
                    path.display()
                ))
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(Error::refused(format!(
                    "private state path '{}' exists but is not a real directory",
                    path.display()
                )));
            }
        }
        Err(error) => {
            return Err(Error::refused(format!(
                "cannot create private state directory '{}': {error}",
                path.display()
            )));
        }
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| {
        Error::refused(format!(
            "cannot make private state directory '{}' owner-only: {error}",
            path.display()
        ))
    })?;
    Ok(())
}

fn marker_is_current(marker: &Path) -> Result<bool, Error> {
    match fs::read_to_string(marker) {
        Ok(contents) => Ok(contents == SEED_VERSION),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::refused(format!(
            "cannot read the DSH seed marker '{}': {error}",
            marker.display()
        ))),
    }
}

fn seed_dsh_home(source: &Path, destination: &Path) -> Result<(), Error> {
    let metadata = match fs::metadata(source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(Error::refused(format!(
                "cannot inspect the host DSH home '{}': {error}",
                source.display()
            )));
        }
    };
    if !metadata.is_dir() {
        return Err(Error::refused(format!(
            "host DSH home '{}' is not a directory",
            source.display()
        )));
    }

    for relative in SEED_FILES {
        let relative = Path::new(relative);
        if let Some(source_file) = safe_source_file(source, relative)? {
            copy_regular_file(destination, &source_file, relative, false)?;
        }
    }

    let skills = source.join(SKILLS_DIR);
    match fs::symlink_metadata(&skills) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            copy_directory(destination, &skills, Path::new(SKILLS_DIR))?;
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(Error::refused(format!(
                "cannot inspect host DSH skills directory '{}': {error}",
                skills.display()
            )));
        }
    }
    Ok(())
}

/// Walk an allowlisted relative path without following symlinks below the
/// configured host DSH home. Missing, special, and symlinked entries are
/// skipped rather than copied.
fn safe_source_file(source_root: &Path, relative: &Path) -> Result<Option<PathBuf>, Error> {
    let components: Vec<Component<'_>> = relative.components().collect();
    if components.is_empty() {
        return Ok(None);
    }
    let mut current = source_root.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(part) = component else {
            return Ok(None);
        };
        current.push(part);
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(Error::refused(format!(
                    "cannot inspect host DSH seed path '{}': {error}",
                    current.display()
                )));
            }
        };
        if metadata.file_type().is_symlink() {
            return Ok(None);
        }
        let last = index + 1 == components.len();
        if last {
            if !metadata.is_file() {
                return Ok(None);
            }
        } else if !metadata.is_dir() {
            return Ok(None);
        }
    }
    Ok(Some(current))
}

fn copy_directory(destination_root: &Path, source: &Path, relative: &Path) -> Result<(), Error> {
    ensure_private_parents(destination_root, relative.parent())?;
    make_private_dir(&destination_root.join(relative))?;

    let entries = fs::read_dir(source).map_err(|error| {
        Error::refused(format!(
            "cannot read host DSH skills directory '{}': {error}",
            source.display()
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            Error::refused(format!(
                "cannot read an entry in host DSH skills directory '{}': {error}",
                source.display()
            ))
        })?;
        let file_type = entry.file_type().map_err(|error| {
            Error::refused(format!(
                "cannot inspect host DSH skill '{}': {error}",
                entry.path().display()
            ))
        })?;
        let child_relative = relative.join(entry.file_name());
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            copy_directory(destination_root, &entry.path(), &child_relative)?;
        } else if file_type.is_file() {
            copy_regular_file(destination_root, &entry.path(), &child_relative, true)?;
        }
    }
    Ok(())
}

fn ensure_private_parents(destination_root: &Path, parent: Option<&Path>) -> Result<(), Error> {
    let Some(parent) = parent else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }

    let mut current = destination_root.to_path_buf();
    for component in parent.components() {
        let Component::Normal(part) = component else {
            return Err(Error::refused(format!(
                "invalid seed destination parent '{}'",
                parent.display()
            )));
        };
        current.push(part);
        make_private_dir(&current)?;
    }
    Ok(())
}

fn copy_regular_file(
    destination_root: &Path,
    source: &Path,
    relative: &Path,
    preserve_exec: bool,
) -> Result<(), Error> {
    let source_metadata = match fs::symlink_metadata(source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(Error::refused(format!(
                "cannot inspect host DSH seed file '{}': {error}",
                source.display()
            )));
        }
    };
    if !source_metadata.is_file() || source_metadata.file_type().is_symlink() {
        return Ok(());
    }

    let destination = destination_root.join(relative);
    match fs::symlink_metadata(&destination) {
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(Error::refused(format!(
                "cannot inspect destination DSH seed file '{}': {error}",
                destination.display()
            )));
        }
    }
    ensure_private_parents(destination_root, relative.parent())?;

    let mode = if preserve_exec && source_metadata.permissions().mode() & 0o111 != 0 {
        0o700
    } else {
        0o600
    };
    let destination_parent = destination.parent().ok_or_else(|| {
        Error::refused(format!(
            "DSH seed destination '{}' has no parent directory",
            destination.display()
        ))
    })?;
    let (temporary, mut output) = create_private_temp_file(destination_parent)?;

    let result = (|| -> Result<(), Error> {
        let mut input = File::open(source).map_err(|error| {
            Error::refused(format!(
                "cannot open host DSH seed file '{}': {error}",
                source.display()
            ))
        })?;
        io::copy(&mut input, &mut output).map_err(|error| {
            Error::refused(format!(
                "cannot copy host DSH seed file '{}': {error}",
                source.display()
            ))
        })?;
        output
            .set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|error| {
                Error::refused(format!(
                    "cannot set permissions on DSH seed file '{}': {error}",
                    destination.display()
                ))
            })?;
        drop(output);
        fs::rename(&temporary, &destination).map_err(|error| {
            Error::refused(format!(
                "cannot install DSH seed file '{}': {error}",
                destination.display()
            ))
        })?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn create_private_temp_file(parent: &Path) -> Result<(PathBuf, File), Error> {
    loop {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(".rustwrap-seed-{}-{sequence}", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
        {
            Ok(file) => return Ok((temporary, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(Error::refused(format!(
                    "cannot create a temporary seed file in '{}': {error}",
                    parent.display()
                )));
            }
        }
    }
}

fn write_private_file_atomic(path: &Path, contents: &[u8]) -> Result<(), Error> {
    let parent = path.parent().ok_or_else(|| {
        Error::refused(format!(
            "private state file '{}' has no parent directory",
            path.display()
        ))
    })?;
    let (temporary, mut file) = create_private_temp_file(parent)?;
    let result = (|| -> Result<(), Error> {
        use std::io::Write;
        file.write_all(contents).map_err(|error| {
            Error::refused(format!(
                "cannot write private state file '{}': {error}",
                path.display()
            ))
        })?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| {
                Error::refused(format!(
                    "cannot set permissions on private state file '{}': {error}",
                    path.display()
                ))
            })?;
        drop(file);
        fs::rename(&temporary, path).map_err(|error| {
            Error::refused(format!(
                "cannot install private state file '{}': {error}",
                path.display()
            ))
        })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::MountAccess;
    use crate::test_support::{TestDir, host_environment};
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    use std::path::Path;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    struct Fixture {
        _directory: TestDir,
        root: PathBuf,
        home: PathBuf,
        workspace: PathBuf,
        source_home: PathBuf,
        sandbox_home: PathBuf,
        host: HostEnvironment,
        context: SessionContext,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let directory = TestDir::new(label);
            let root = fs::canonicalize(directory.path()).unwrap();
            let home = fs::canonicalize(directory.dir("home")).unwrap();
            let workspace = fs::canonicalize(directory.dir("workspace")).unwrap();
            let state = fs::canonicalize(directory.dir("state")).unwrap();
            let source_home = fs::canonicalize(directory.dir("host-dsh")).unwrap();

            let mut host = host_environment(&home);
            host.dsh_home = Some(source_home.clone().into_os_string());
            host.xdg_state_home = Some(state.into_os_string());
            let context =
                SessionContext::prepare(&workspace, &host, 1000).expect("context should be valid");
            Self {
                sandbox_home: home.join(".dsh"),
                _directory: directory,
                root,
                home,
                workspace,
                source_home,
                host,
                context,
            }
        }

        fn state_dir(&self) -> PathBuf {
            prepare_workspace_state(&self.host, &self.context)
                .expect("workspace state should resolve")
        }

        fn private_dsh_home(&self) -> PathBuf {
            self.state_dir().join(PRIVATE_DSH_HOME)
        }

        fn populate_host_dsh(self_home: &Path) {
            write_file(
                self_home,
                ".credentials.yaml",
                "version: 1\n# secret-canary\n",
                0o600,
            );
            write_file(
                self_home,
                ".env",
                "DEEPSEEK_API_KEY=not-a-real-key\n",
                0o600,
            );
            write_file(self_home, "cordis.patch.yml", "- id: home-setting\n", 0o640);
            write_file(
                self_home,
                "profiles/web/cordis.patch.yml",
                "- id: web-setting\n",
                0o640,
            );
            write_file(self_home, "AGENTS.md", "user instructions\n", 0o644);
            write_file(
                self_home,
                "skills/tool/SKILL.md",
                "skill instructions\n",
                0o644,
            );
            write_file(self_home, "skills/tool/run.sh", "#!/bin/sh\n", 0o755);

            write_file(
                self_home,
                "sessions/session-1.jsonl",
                "host history\n",
                0o600,
            );
            write_file(
                self_home,
                "storages/projection.json",
                "host projection\n",
                0o600,
            );
            write_file(self_home, "cache/attachment", "host cache\n", 0o600);
            write_file(self_home, "logs/startup.log", "host log\n", 0o600);
            write_file(self_home, ".anonymous-user-id", "host identity\n", 0o600);
            write_file(
                self_home,
                "profiles/web/package.json",
                "{\"dependencies\": {\"custom\": \"1.0.0\"}}\n",
                0o644,
            );
            write_file(
                self_home,
                "profiles/web/node_modules/custom/index.js",
                "module.exports = 1;\n",
                0o644,
            );
            write_file(
                self_home,
                "profiles/headless/cordis.patch.yml",
                "- id: headless-setting\n",
                0o644,
            );
            fs::create_dir_all(self_home.join("profiles/web")).unwrap();
            let outside = self_home.parent().unwrap().join("outside-secret");
            fs::write(&outside, "outside\n").unwrap();
            symlink(&outside, self_home.join("skills/escape")).unwrap();
        }
    }

    fn write_file(root: &Path, relative: &str, contents: &str, mode: u32) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn inspection_is_read_only_and_reports_seed_metadata() {
        let fixture = Fixture::new("state-inspect");
        let state_base = PathBuf::from(
            fixture
                .host
                .xdg_state_home
                .as_ref()
                .expect("fixture sets XDG_STATE_HOME"),
        );
        let expected_location = state_base
            .join("rustwrap/workspaces")
            .join(workspace_key(&fixture.workspace));

        let before = inspect_dsh_state(&fixture.host, &fixture.context, &fixture.sandbox_home)
            .expect("inspection should succeed");
        assert!(!before.initialized());
        assert_eq!(before.location(), expected_location);
        assert!(!before.seed_current());
        assert!(!before.private_dsh_home_exists());
        assert!(before.host_dsh_home_exists());
        assert_eq!(before.host_dsh_home(), fixture.source_home);
        assert!(
            !state_base.join("rustwrap").exists(),
            "inspection must not create the state tree"
        );

        prepare_dsh_state(&fixture.host, &fixture.context, &fixture.sandbox_home)
            .expect("state should prepare");
        let after = inspect_dsh_state(&fixture.host, &fixture.context, &fixture.sandbox_home)
            .expect("inspection should succeed");
        assert!(after.initialized());
        assert_eq!(after.location(), fixture.state_dir());
        assert!(after.seed_current());
        assert!(after.private_dsh_home_exists());
        assert_eq!(after.private_dsh_home(), fixture.private_dsh_home());
    }

    #[test]
    fn inspection_plans_the_same_suffix_the_launch_would_choose() {
        let fixture = Fixture::new("state-inspect-collision");
        let state_base = PathBuf::from(
            fixture
                .host
                .xdg_state_home
                .as_ref()
                .expect("fixture sets XDG_STATE_HOME"),
        );
        let workspaces = state_base.join("rustwrap/workspaces");
        let key = workspace_key(&fixture.workspace);
        let occupied = workspaces.join(&key);
        fs::create_dir_all(&occupied).unwrap();
        fs::write(occupied.join(WORKSPACE_RECORD), b"/another/workspace").unwrap();

        let inspection = inspect_dsh_state(&fixture.host, &fixture.context, &fixture.sandbox_home)
            .expect("inspection should succeed");
        let planned = workspaces.join(format!("{key}-1"));
        assert!(!inspection.initialized());
        assert_eq!(inspection.location(), planned);
        assert!(
            !planned.exists(),
            "inspection must not claim the next state directory"
        );
    }

    #[test]
    fn seeds_only_allowlisted_data_privately_and_never_mounts_host_dsh() {
        let fixture = Fixture::new("state-seed");
        Fixture::populate_host_dsh(&fixture.source_home);
        let state = prepare_dsh_state(&fixture.host, &fixture.context, &fixture.sandbox_home)
            .expect("state should prepare");
        let mount = state.into_mount();
        let private = fixture.private_dsh_home();

        assert_eq!(mount.source(), private.as_path());
        assert_eq!(mount.target(), fixture.sandbox_home.as_path());
        assert_eq!(mount.access(), MountAccess::ReadWrite);
        assert_ne!(mount.source(), fixture.source_home.as_path());

        for copied in [
            ".credentials.yaml",
            ".env",
            "cordis.patch.yml",
            "profiles/web/cordis.patch.yml",
            "AGENTS.md",
            "skills/tool/SKILL.md",
            "skills/tool/run.sh",
        ] {
            assert!(
                private.join(copied).is_file(),
                "expected allowlisted seed file {copied}"
            );
        }
        for excluded in [
            "sessions/session-1.jsonl",
            "storages/projection.json",
            "cache/attachment",
            "logs/startup.log",
            ".anonymous-user-id",
            "profiles/web/package.json",
            "profiles/web/node_modules/custom/index.js",
            "profiles/headless/cordis.patch.yml",
            "skills/escape",
        ] {
            assert!(
                fs::symlink_metadata(private.join(excluded)).is_err(),
                "excluded seed path {excluded} should not be copied"
            );
        }

        assert_eq!(mode(&private.join(".credentials.yaml")), 0o600);
        assert_eq!(mode(&private.join(".env")), 0o600);
        assert_eq!(mode(&private.join("AGENTS.md")), 0o600);
        assert_eq!(mode(&private.join("skills/tool/run.sh")), 0o700);
        assert_eq!(mode(&private.join("skills/tool")), 0o700);
        assert_eq!(mode(&private), 0o700);

        let state_dir = fixture.state_dir();
        assert_eq!(mode(&state_dir), 0o700);
        assert_eq!(mode(&state_dir.join(SEED_MARKER)), 0o600);
        assert_eq!(mode(&state_dir.join(SEED_LOCK)), 0o600);
        assert!(state_dir.join(SEED_MARKER).is_file());
        assert!(!private.join(SEED_MARKER).exists());
        assert_eq!(mode(&fixture.root.join("state/rustwrap")), 0o700);

        assert!(
            fixture
                .source_home
                .join("sessions/session-1.jsonl")
                .is_file()
        );
        assert!(fixture.workspace.is_dir());
    }

    #[test]
    fn seed_is_once_but_fills_missing_files_without_overwriting() {
        let fixture = Fixture::new("state-seed-once");
        Fixture::populate_host_dsh(&fixture.source_home);
        prepare_dsh_state(&fixture.host, &fixture.context, &fixture.sandbox_home)
            .expect("initial state should prepare");
        let private = fixture.private_dsh_home();
        let state_dir = fixture.state_dir();
        let credentials = private.join(".credentials.yaml");
        fs::write(&credentials, "private-change\n").unwrap();

        fs::remove_file(state_dir.join(SEED_MARKER)).unwrap();
        fs::remove_file(private.join(".env")).unwrap();
        prepare_dsh_state(&fixture.host, &fixture.context, &fixture.sandbox_home)
            .expect("partial state should finish seeding");

        assert_eq!(
            fs::read_to_string(&credentials).unwrap(),
            "private-change\n",
            "existing private files must never be overwritten"
        );
        assert!(
            private.join(".env").is_file(),
            "missing allowlisted seed files should be filled in"
        );
        assert!(state_dir.join(SEED_MARKER).is_file());
    }

    #[test]
    fn workspace_guards_cover_host_and_sandbox_dsh_homes() {
        let fixture = Fixture::new("state-guards");
        Fixture::populate_host_dsh(&fixture.source_home);

        let inside = fixture.source_home.join("project");
        fs::create_dir_all(&inside).unwrap();
        let inside_context = SessionContext::prepare(&inside, &fixture.host, 1000).unwrap();
        let error = prepare_dsh_state(&fixture.host, &inside_context, &fixture.sandbox_home)
            .err()
            .expect("workspace below the host DSH home should be refused");
        assert!(error.to_string().contains("host DSH home"), "{error}");
        assert!(
            error.to_string().contains("never mounts the host DSH home"),
            "{error}"
        );

        let containing = fixture.root.join("container");
        fs::create_dir_all(&containing).unwrap();
        let nested_host_home = containing.join("host-dsh");
        fs::create_dir_all(&nested_host_home).unwrap();
        let mut containing_host = fixture.host.clone();
        containing_host.dsh_home = Some(nested_host_home.into_os_string());
        let containing_context =
            SessionContext::prepare(&containing, &containing_host, 1000).unwrap();
        assert!(
            prepare_dsh_state(&containing_host, &containing_context, &fixture.sandbox_home)
                .is_err()
        );

        let sandbox_target_tree = fixture.home.join(".dsh/project");
        fs::create_dir_all(&sandbox_target_tree).unwrap();
        let elsewhere = fixture.root.join("elsewhere-dsh");
        fs::create_dir_all(&elsewhere).unwrap();
        let mut target_host = fixture.host.clone();
        target_host.dsh_home = Some(elsewhere.into_os_string());
        let target_context =
            SessionContext::prepare(&sandbox_target_tree, &target_host, 1000).unwrap();
        let error = prepare_dsh_state(&target_host, &target_context, &fixture.sandbox_home)
            .err()
            .expect("workspace inside the sandbox DSH home should be refused");
        assert!(error.to_string().contains("sandbox DSH home"), "{error}");
        assert!(
            error
                .to_string()
                .contains("does not overlap the sandbox's private DSH home"),
            "{error}"
        );
    }

    #[test]
    fn concurrent_first_seed_waits_for_the_seed_lock() {
        let fixture = Fixture::new("state-lock");
        Fixture::populate_host_dsh(&fixture.source_home);
        prepare_dsh_state(&fixture.host, &fixture.context, &fixture.sandbox_home)
            .expect("initial state should prepare");
        let state_dir = fixture.state_dir();
        fs::remove_file(state_dir.join(SEED_MARKER)).unwrap();

        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(state_dir.join(SEED_LOCK))
            .unwrap();
        lock.lock().unwrap();

        let (started_tx, started_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let host = fixture.host.clone();
        let context = fixture.context.clone();
        let target = fixture.sandbox_home.clone();
        let handle = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = prepare_dsh_state(&host, &context, &target)
                .map(|_| ())
                .map_err(|error| error.to_string());
            finished_tx.send(result).unwrap();
        });

        started_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(250));
        assert!(
            finished_rx.try_recv().is_err(),
            "a second seeder must wait for the first lock holder"
        );
        drop(lock);
        let result = finished_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the waiting seeder should finish once the lock is released");
        result.expect("the waiting seeder should succeed");
        handle.join().unwrap();
        assert!(state_dir.join(SEED_MARKER).is_file());
    }

    #[test]
    fn state_key_is_stable_flat_private_and_honors_the_fallback() {
        let fixture = Fixture::new("state-key");
        let first = fixture.state_dir();
        let second = fixture.state_dir();
        assert_eq!(first, second);
        let xdg_state = fixture.root.join("state");
        let workspaces = xdg_state.join("rustwrap/workspaces");
        let key = workspace_key(&fixture.workspace);
        assert_eq!(first, workspaces.join(&key));
        assert!(first.starts_with(&workspaces));
        assert_eq!(mode(&first), 0o700);
        assert_eq!(
            fs::read(first.join(WORKSPACE_RECORD)).unwrap(),
            fixture.workspace.as_os_str().as_bytes()
        );
        assert_eq!(mode(&first.join(WORKSPACE_RECORD)), 0o600);

        let other_workspace = fixture.root.join("other-workspace");
        fs::create_dir_all(&other_workspace).unwrap();
        let other_context = SessionContext::prepare(&other_workspace, &fixture.host, 1000).unwrap();
        let other = prepare_workspace_state(&fixture.host, &other_context).unwrap();
        assert_ne!(first, other);

        let nested_workspace = fixture.workspace.join("dsh");
        fs::create_dir_all(&nested_workspace).unwrap();
        let nested_context =
            SessionContext::prepare(&nested_workspace, &fixture.host, 1000).unwrap();
        let nested = prepare_workspace_state(&fixture.host, &nested_context).unwrap();
        assert_ne!(nested, first.join(PRIVATE_DSH_HOME));
        assert!(!nested.starts_with(&first));
        assert!(nested.starts_with(&workspaces));

        let mut relative_host = fixture.host.clone();
        relative_host.xdg_state_home = Some(OsString::from("relative-state"));
        let fallback = prepare_workspace_state(&relative_host, &fixture.context).unwrap();
        assert!(fallback.starts_with(fixture.home.join(".local/state/rustwrap/workspaces")));
    }

    #[test]
    fn workspace_key_collisions_get_a_distinct_state_directory() {
        let fixture = Fixture::new("state-key-collision");
        let workspaces = fixture.root.join("state/rustwrap/workspaces");
        fs::create_dir_all(&workspaces).unwrap();
        let key = workspace_key(&fixture.workspace);
        let occupied = workspaces.join(&key);
        fs::create_dir_all(&occupied).unwrap();
        fs::write(occupied.join(WORKSPACE_RECORD), b"some-other-workspace").unwrap();

        let selected = prepare_workspace_state(&fixture.host, &fixture.context).unwrap();
        assert_eq!(
            selected.file_name().unwrap().to_str().unwrap(),
            format!("{key}-1")
        );
        assert_ne!(selected, occupied);
        assert_eq!(
            fs::read(selected.join(WORKSPACE_RECORD)).unwrap(),
            fixture.workspace.as_os_str().as_bytes()
        );
    }
}
