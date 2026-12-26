use crate::error::Error;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// The result of looking for a host executable on PATH.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExecutableLookup {
    Found(PathBuf),
    /// At least one candidate existed, but every usable candidate was inside
    /// the untrusted workspace.
    OnlyInWorkspace,
    Missing,
}

/// Locate an executable on the host PATH without executing it.
///
/// Relative and empty PATH entries are ignored. Candidates that live inside
/// the workspace (including a workspace-owned symlink to an outside binary)
/// are never trusted as host runtime tools.
pub(crate) fn find_executable_on_path(
    name: &str,
    path: &OsStr,
    workspace: &Path,
) -> ExecutableLookup {
    let mut found_in_workspace = false;
    for directory in env::split_paths(path) {
        if directory.as_os_str().is_empty() || !directory.is_absolute() {
            continue;
        }
        let candidate = directory.join(name);
        let Ok(metadata) = fs::metadata(&candidate) else {
            continue;
        };
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            continue;
        }
        let Ok(canonical) = fs::canonicalize(&candidate) else {
            continue;
        };
        if candidate.starts_with(workspace)
            || directory.starts_with(workspace)
            || canonical.starts_with(workspace)
        {
            found_in_workspace = true;
            continue;
        }
        return ExecutableLookup::Found(canonical);
    }

    if found_in_workspace {
        ExecutableLookup::OnlyInWorkspace
    } else {
        ExecutableLookup::Missing
    }
}

/// A mount root is safe when it is not the filesystem root and neither
/// contains nor lies inside the synthetic home or the workspace.
pub(crate) fn is_safe_mount_root(candidate: &Path, home: &Path, workspace: &Path) -> bool {
    candidate.is_absolute()
        && candidate != Path::new("/")
        && !home.starts_with(candidate)
        && !workspace.starts_with(candidate)
        && !candidate.starts_with(workspace)
}

/// A PATH entry can be represented in the environment only when it is
/// absolute and cannot split the colon-separated value.
pub(crate) fn path_entry_is_usable(path: &Path) -> bool {
    path.is_absolute() && !path.as_os_str().as_bytes().contains(&b':')
}

/// Build the sandbox PATH from provider additions followed by the base PATH.
///
/// Additions are ordered deterministically, deduplicated, and never move an
/// entry that already exists in the base PATH. Empty, relative, and
/// unrepresentable entries are ignored.
pub(crate) fn compose_sandbox_path(base: &OsStr, additions: &[PathBuf]) -> Result<OsString, Error> {
    let mut base_entries: Vec<PathBuf> = Vec::new();
    for entry in env::split_paths(base) {
        if entry.as_os_str().is_empty()
            || !path_entry_is_usable(&entry)
            || base_entries.contains(&entry)
        {
            continue;
        }
        base_entries.push(entry);
    }

    let mut entries: Vec<PathBuf> = Vec::new();
    for addition in additions {
        if !path_entry_is_usable(addition)
            || base_entries.contains(addition)
            || entries.contains(addition)
        {
            continue;
        }
        entries.push(addition.clone());
    }
    entries.extend(base_entries);

    env::join_paths(entries)
        .map_err(|error| Error::backend(format!("cannot construct the sandbox PATH: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDir;
    use std::os::unix::fs::symlink;

    fn write_executable(path: &Path) {
        fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn finds_the_first_safe_candidate_and_ignores_relative_and_workspace_entries() {
        let directory = TestDir::new("paths-find");
        let workspace = directory.dir("workspace");
        let workspace_bin = workspace.join("bin");
        fs::create_dir_all(&workspace_bin).unwrap();
        write_executable(&workspace_bin.join("cargo"));

        let outside_bin = directory.dir("outside/bin");
        write_executable(&outside_bin.join("cargo"));
        let relative = PathBuf::from("relative-bin");
        let path = env::join_paths([relative, workspace_bin.clone(), outside_bin.clone()]).unwrap();

        assert_eq!(
            find_executable_on_path("cargo", &path, &fs::canonicalize(&workspace).unwrap()),
            ExecutableLookup::Found(fs::canonicalize(outside_bin.join("cargo")).unwrap())
        );

        let only_workspace = env::join_paths([workspace_bin]).unwrap();
        assert_eq!(
            find_executable_on_path(
                "cargo",
                &only_workspace,
                &fs::canonicalize(&workspace).unwrap()
            ),
            ExecutableLookup::OnlyInWorkspace
        );
        assert_eq!(
            find_executable_on_path("missing", &only_workspace, &workspace),
            ExecutableLookup::Missing
        );
    }

    #[test]
    fn rejects_a_workspace_owned_symlink_even_when_its_target_is_outside() {
        let directory = TestDir::new("paths-workspace-symlink");
        let workspace = directory.dir("workspace");
        let outside = directory.dir("outside");
        write_executable(&outside.join("cargo"));
        fs::create_dir_all(workspace.join("bin")).unwrap();
        symlink(outside.join("cargo"), workspace.join("bin/cargo")).unwrap();

        let path = env::join_paths([workspace.join("bin")]).unwrap();
        assert_eq!(
            find_executable_on_path("cargo", &path, &fs::canonicalize(&workspace).unwrap()),
            ExecutableLookup::OnlyInWorkspace
        );
    }

    #[test]
    fn composes_additions_before_the_base_without_moving_existing_entries() {
        let base = OsStr::new("/usr/local/bin:/usr/bin:/bin");
        let composed = compose_sandbox_path(
            base,
            &[
                PathBuf::from("/opt/cargo/bin"),
                PathBuf::from("/bin"),
                PathBuf::from("/opt/cargo/bin"),
                PathBuf::from("relative"),
                PathBuf::from("/bad:entry"),
            ],
        )
        .unwrap();
        assert_eq!(
            composed,
            OsString::from("/opt/cargo/bin:/usr/local/bin:/usr/bin:/bin")
        );
    }

    #[test]
    fn ignores_empty_and_duplicate_base_entries() {
        let base = OsStr::new("/usr/bin::/bin:/usr/bin");
        let composed = compose_sandbox_path(base, &[]).unwrap();
        assert_eq!(composed, OsString::from("/usr/bin:/bin"));
    }

    #[test]
    fn identifies_unsafe_mount_roots() {
        let home = Path::new("/home/alice");
        let workspace = Path::new("/home/alice/project");
        assert!(is_safe_mount_root(
            Path::new("/home/alice/.cargo"),
            home,
            workspace
        ));
        assert!(!is_safe_mount_root(
            Path::new("/home/alice/project/toolchain"),
            home,
            workspace
        ));
        assert!(!is_safe_mount_root(Path::new("/home"), home, workspace));
        assert!(!is_safe_mount_root(Path::new("/"), home, workspace));
    }
}
