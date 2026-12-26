use crate::error::Error;
use crate::host::paths::{ExecutableLookup, find_executable_on_path, is_safe_mount_root};
use crate::session::{BindMount, HostEnvironment, SessionContext};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

const NODE: &str = "node";
const DSH: &str = "dsh";
const DSH_PACKAGE: &str = "@deepseek-ai/dsh";
const DSH_AGENTS_HOME_DIR: &str = ".agents";
const BIN_DIR: &str = ".bin";

/// Where the host DSH installation was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DshRuntimeSource {
    /// An executable resolved from the host PATH.
    Path,
    /// A completed npx installation in npm's cache.
    NpxCache,
}

/// Host-resolved DSH runtime. All mounts are read-only; writable DSH state is
/// added separately by the state service.
pub struct DshRuntime {
    command_prefix: Vec<OsString>,
    environment: BTreeMap<String, OsString>,
    mounts: Vec<BindMount>,
    path_entries: Vec<PathBuf>,
    source: DshRuntimeSource,
}

impl DshRuntime {
    pub fn command_prefix(&self) -> &[OsString] {
        &self.command_prefix
    }

    pub fn environment(&self) -> &BTreeMap<String, OsString> {
        &self.environment
    }

    pub fn mounts(&self) -> &[BindMount] {
        &self.mounts
    }

    pub fn path_entries(&self) -> &[PathBuf] {
        &self.path_entries
    }

    pub fn source(&self) -> DshRuntimeSource {
        self.source
    }

    pub fn into_parts(
        self,
    ) -> (
        Vec<OsString>,
        BTreeMap<String, OsString>,
        Vec<BindMount>,
        Vec<PathBuf>,
    ) {
        (
            self.command_prefix,
            self.environment,
            self.mounts,
            self.path_entries,
        )
    }
}

/// Effective host DSH home. This is a seed source only; it is never mounted.
pub fn effective_host_dsh_home(
    host: &HostEnvironment,
    context: &SessionContext,
) -> Result<PathBuf, Error> {
    let path = match host.dsh_home.clone() {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => context.home().join(".dsh"),
    };
    if !path.is_absolute() {
        return Err(Error::refused(format!(
            "DSH_HOME '{}' must be an absolute path; set it to an absolute path or unset it to \
             use the host home's .dsh directory",
            path.display(),
        )));
    }
    Ok(path)
}

/// Resolve Node and DSH from the host PATH and expose exactly the runtime
/// trees, plus the optional shared DSH instructions, read-only.
pub fn resolve_runtime(
    host: &HostEnvironment,
    context: &SessionContext,
) -> Result<DshRuntime, Error> {
    let path = host.path.as_deref().ok_or_else(|| {
        Error::backend(
            "cannot find Node and DSH because PATH is not set in the host environment; run \
             rw from a shell with PATH set",
        )
    })?;

    let node = find_host_executable(NODE, path, context.workspace())?;
    let (dsh, source) = match find_executable_on_path(DSH, path, context.workspace()) {
        ExecutableLookup::Found(dsh) => (dsh, DshRuntimeSource::Path),
        ExecutableLookup::OnlyInWorkspace => {
            return Err(Error::backend(format!(
                "found '{DSH}' only inside the workspace, which is not trusted to provide the \
                 sandbox runtime; install it outside the workspace and put it on PATH"
            )));
        }
        ExecutableLookup::Missing => match find_npx_cached_dsh(host, context) {
            Some(dsh) => (dsh, DshRuntimeSource::NpxCache),
            None => {
                return Err(Error::backend(format!(
                    "cannot find '{DSH}' on PATH or in the npm npx cache; install DSH with \
                     'npm install -g {DSH_PACKAGE}', or run 'npx {DSH_PACKAGE} web' once so rw \
                     can use the cached install; rw never runs npx itself"
                )));
            }
        },
    };
    validate_node_compatibility(&node, &dsh)?;
    let node_bin_dir = node.parent().ok_or_else(|| {
        Error::backend(format!(
            "Node executable '{}' has no parent directory",
            node.display()
        ))
    })?;

    let node_root = choose_node_root(node_bin_dir, context.home(), context.workspace())?;
    let node_modules = choose_dsh_node_modules(&dsh, context.home(), context.workspace())?;
    let dsh_bin_dir = node_modules.join(BIN_DIR);

    let mut environment = BTreeMap::new();
    let mut mounts = Vec::new();
    add_runtime_mount(&mut mounts, &node_root);
    add_runtime_mount(&mut mounts, &node_modules);

    let mut path_entries = vec![node_bin_dir.to_path_buf()];
    if dsh_bin_dir.is_dir() {
        path_entries.push(dsh_bin_dir);
    }

    if let Some(agents_home) = shared_agents_home(host, context)? {
        add_target_mount(&mut mounts, &agents_home, &agents_home);
        environment.insert("DSH_AGENTS_HOME".to_owned(), agents_home.into_os_string());
    }

    Ok(DshRuntime {
        command_prefix: vec![node.into_os_string(), dsh.into_os_string()],
        environment,
        mounts,
        path_entries,
        source,
    })
}

/// Find a completed npx installation of DSH without invoking npx or npm.
///
/// Only the cached package's `node_modules/.bin/dsh` is considered, and its
/// resolved entrypoint must stay inside the matching `@deepseek-ai/dsh`
/// package. When several npx cache entries contain DSH, the most recently
/// modified package manifest wins.
fn find_npx_cached_dsh(host: &HostEnvironment, context: &SessionContext) -> Option<PathBuf> {
    let cache = match host.npm_cache.as_deref() {
        Some(value) if Path::new(value).is_absolute() => PathBuf::from(value),
        _ => context.home().join(".npm"),
    };
    let mut candidates: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in fs::read_dir(cache.join("_npx")).ok()?.flatten() {
        if let Some(candidate) = npx_cached_dsh(&entry.path(), context.workspace()) {
            candidates.push(candidate);
        }
    }
    candidates.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    candidates.pop().map(|(_, dsh)| dsh)
}

fn npx_cached_dsh(install: &Path, workspace: &Path) -> Option<(SystemTime, PathBuf)> {
    if !install.is_dir() {
        return None;
    }
    let node_modules = fs::canonicalize(install.join("node_modules")).ok()?;
    let package = fs::canonicalize(node_modules.join(DSH_PACKAGE)).ok()?;
    if node_modules.starts_with(workspace) || package.starts_with(workspace) {
        return None;
    }
    let package_json = package.join("package.json");
    let contents = fs::read_to_string(&package_json).ok()?;
    if extract_json_string_field(&contents, "name").as_deref() != Some(DSH_PACKAGE) {
        return None;
    }
    let candidate = node_modules.join(BIN_DIR).join(DSH);
    let metadata = fs::metadata(&candidate).ok()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return None;
    }
    let resolved = fs::canonicalize(&candidate).ok()?;
    if !resolved.starts_with(&package) {
        return None;
    }
    let modified = fs::metadata(&package_json).ok()?.modified().ok()?;
    Some((modified, resolved))
}

fn extract_json_string_field(contents: &str, field: &str) -> Option<String> {
    let key = format!("\"{field}\"");
    let key_start = contents.find(&key)?;
    let after_key = &contents[key_start + key.len()..];
    let colon = after_key.find(':')?;
    let value = after_key[colon + 1..].trim_start();
    let value = value.strip_prefix('"')?;
    let end = value.find('"')?;
    Some(value[..end].to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
}

/// Check DSH's declared Node engine range without executing DSH itself. Node
/// is only invoked with `--version`. Unsupported semver syntax fails open, and
/// prerelease tags are ignored, matching the looser check the runner has
/// historically accepted.
fn validate_node_compatibility(node: &Path, dsh: &Path) -> Result<(), Error> {
    let Some(package_json) = find_package_json(dsh) else {
        return Ok(());
    };
    let contents = match fs::read_to_string(&package_json) {
        Ok(contents) => contents,
        Err(_) => return Ok(()),
    };
    let Some(range) = extract_engines_node(&contents) else {
        return Ok(());
    };

    let output = Command::new(node)
        .arg("--version")
        .output()
        .map_err(|error| {
            Error::backend(format!(
                "cannot run Node '{}' to check compatibility with DSH: {error}",
                node.display()
            ))
        })?;
    if !output.status.success() {
        return Err(Error::backend(format!(
            "Node '{} --version' failed with {}; fix the Node installation before running \
             rw dsh",
            node.display(),
            output.status
        )));
    }
    let reported = String::from_utf8_lossy(&output.stdout);
    let version = parse_version_text(reported.trim()).ok_or_else(|| {
        Error::backend(format!(
            "cannot parse the version reported by Node '{}': {:?}",
            node.display(),
            reported.trim()
        ))
    })?;

    match node_satisfies_range(version, &range) {
        Some(true) | None => Ok(()),
        Some(false) => Err(Error::backend(format!(
            "Node {} at '{}' does not satisfy DSH's engines.node requirement '{range}'",
            display_version(version),
            node.display()
        ))),
    }
}

fn find_package_json(dsh: &Path) -> Option<PathBuf> {
    for ancestor in dsh.ancestors().skip(1) {
        let candidate = ancestor.join("package.json");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn extract_engines_node(contents: &str) -> Option<String> {
    const KEY: &str = "\"engines\"";
    let key_start = contents.find(KEY)?;
    let after_key = &contents[key_start + KEY.len()..];
    let colon = after_key.find(':')?;
    let after_colon = after_key[colon + 1..].trim_start();
    if !after_colon.starts_with('{') {
        return None;
    }
    let object = extract_json_object(after_colon)?;
    let node_key = object.find("\"node\"")?;
    let after_node = &object[node_key + "\"node\"".len()..];
    let colon = after_node.find(':')?;
    let value = after_node[colon + 1..].trim_start();
    let value = value.strip_prefix('"')?;
    let end = value.find('"')?;
    let range = &value[..end];
    if range.contains('\\') {
        return None;
    }
    Some(range.to_owned())
}

fn extract_json_object(contents: &str) -> Option<&str> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (index, character) in contents.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        match character {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&contents[..=index]);
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_version_text(text: &str) -> Option<Version> {
    let text = text.trim();
    let text = text.strip_prefix('v').unwrap_or(text);
    let end = text.find(['-', '+']).unwrap_or(text.len());
    parse_three_part_version(&text[..end])
}

fn parse_three_part_version(text: &str) -> Option<Version> {
    let mut parts = text.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Version {
        major,
        minor,
        patch,
    })
}

fn display_version(version: Version) -> String {
    format!("{}.{}.{}", version.major, version.minor, version.patch)
}

/// Evaluate a DSH engine range. Returns `None` when the range uses syntax we
/// do not implement, so a future DSH range cannot accidentally reject a valid
/// Node installation.
fn node_satisfies_range(version: Version, range: &str) -> Option<bool> {
    for alternative in range.split("||") {
        let alternative = alternative.replace(',', " ");
        if satisfies_alternative(version, &alternative)? {
            return Some(true);
        }
    }
    Some(false)
}

fn satisfies_alternative(version: Version, alternative: &str) -> Option<bool> {
    let raw: Vec<&str> = alternative.split_whitespace().collect();
    if raw.is_empty() {
        return None;
    }

    let mut tokens = Vec::new();
    let mut index = 0;
    while index < raw.len() {
        let token = raw[index];
        if matches!(token, ">=" | "<=" | ">" | "<" | "^" | "~" | "=") {
            let value = raw.get(index + 1)?;
            tokens.push(format!("{token}{value}"));
            index += 2;
        } else if token == "-" {
            return None;
        } else {
            tokens.push(token.to_owned());
            index += 1;
        }
    }

    for token in tokens {
        if matches!(token.as_str(), "*" | "x" | "X") {
            continue;
        }
        let (operator, value) = split_operator(&token)?;
        let candidate = parse_three_part_version(value)?;
        let satisfied = match operator {
            ">=" => version >= candidate,
            ">" => version > candidate,
            "<=" => version <= candidate,
            "<" => version < candidate,
            "" | "=" => version == candidate,
            "^" => {
                let upper = if candidate.major > 0 {
                    Version {
                        major: candidate.major + 1,
                        minor: 0,
                        patch: 0,
                    }
                } else if candidate.minor > 0 {
                    Version {
                        major: 0,
                        minor: candidate.minor + 1,
                        patch: 0,
                    }
                } else {
                    Version {
                        major: 0,
                        minor: 0,
                        patch: candidate.patch + 1,
                    }
                };
                version >= candidate && version < upper
            }
            "~" => {
                let upper = Version {
                    major: candidate.major,
                    minor: candidate.minor + 1,
                    patch: 0,
                };
                version >= candidate && version < upper
            }
            _ => return None,
        };
        if !satisfied {
            return Some(false);
        }
    }
    Some(true)
}

fn split_operator(token: &str) -> Option<(&str, &str)> {
    for operator in [">=", "<=", ">", "<", "^", "~", "="] {
        if let Some(value) = token.strip_prefix(operator) {
            return (!value.is_empty()).then_some((operator, value));
        }
    }
    (!token.is_empty()).then_some(("", token))
}

fn find_host_executable(name: &str, path: &OsStr, workspace: &Path) -> Result<PathBuf, Error> {
    match find_executable_on_path(name, path, workspace) {
        ExecutableLookup::Found(path) => Ok(path),
        ExecutableLookup::OnlyInWorkspace => Err(Error::backend(format!(
            "found '{name}' only inside the workspace, which is not trusted to provide the \
             sandbox runtime; install it outside the workspace and put it on PATH"
        ))),
        ExecutableLookup::Missing => Err(Error::backend(format!(
            "cannot find '{name}' on PATH; install it and make it available before running \
             rw dsh"
        ))),
    }
}

fn choose_node_root(node_bin_dir: &Path, home: &Path, workspace: &Path) -> Result<PathBuf, Error> {
    if node_bin_dir.file_name() == Some(OsStr::new("bin"))
        && let Some(prefix) = node_bin_dir.parent()
        && looks_like_node_distribution(prefix)
        && is_safe_mount_root(prefix, home, workspace)
    {
        return Ok(prefix.to_path_buf());
    }

    if is_safe_mount_root(node_bin_dir, home, workspace) {
        return Ok(node_bin_dir.to_path_buf());
    }

    Err(Error::backend(format!(
        "Node is installed in '{}', which cannot be exposed read-only without revealing the \
         sandbox home or workspace; use a system Node or an NVM-style installation",
        node_bin_dir.display()
    )))
}

fn looks_like_node_distribution(prefix: &Path) -> bool {
    prefix.join("bin").join(NODE).is_file()
        && (prefix.join("lib/node_modules").is_dir() || prefix.join("include/node").is_dir())
}

fn choose_dsh_node_modules(
    entrypoint: &Path,
    home: &Path,
    workspace: &Path,
) -> Result<PathBuf, Error> {
    let mut candidates = Vec::new();
    for ancestor in entrypoint.ancestors() {
        if ancestor.file_name() == Some(OsStr::new("node_modules")) {
            candidates.push(ancestor.to_path_buf());
        }
    }
    candidates.reverse();
    candidates
        .into_iter()
        .find(|candidate| is_safe_mount_root(candidate, home, workspace))
        .ok_or_else(|| {
            Error::backend(format!(
                "DSH entrypoint '{}' is not inside a node_modules installation that can be \
                 exposed read-only without revealing the sandbox home or workspace",
                entrypoint.display()
            ))
        })
}

fn covered_by_base(path: &Path) -> bool {
    ["/usr", "/bin", "/sbin", "/lib", "/lib64"]
        .iter()
        .any(|root| path.starts_with(root))
}

fn add_runtime_mount(mounts: &mut Vec<BindMount>, path: &Path) {
    add_target_mount(mounts, path, path);
}

fn add_target_mount(mounts: &mut Vec<BindMount>, source: &Path, target: &Path) {
    if covered_by_base(target) {
        return;
    }
    if mounts.iter().any(|mount| mount.target() == target) {
        return;
    }
    mounts.push(BindMount::read_only(source, target));
}

fn shared_agents_home(
    host: &HostEnvironment,
    context: &SessionContext,
) -> Result<Option<PathBuf>, Error> {
    let path = match host.dsh_agents_home.clone() {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            if !path.is_absolute() {
                return Err(Error::refused(format!(
                    "DSH_AGENTS_HOME '{}' must be an absolute path; set it to an absolute path or \
                     unset it to use the host home's .agents directory",
                    path.display(),
                )));
            }
            path
        }
        _ => context.home().join(DSH_AGENTS_HOME_DIR),
    };

    match fs::metadata(&path) {
        Ok(metadata) if metadata.is_dir() => Ok(Some(path)),
        Ok(_) => Err(Error::refused(format!(
            "DSH_AGENTS_HOME '{}' is not a directory; update DSH_AGENTS_HOME or unset it",
            path.display(),
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::refused(format!(
            "cannot inspect DSH_AGENTS_HOME '{}': {error}",
            path.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestDir, host_environment};
    use std::env;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct Fixture {
        directory: TestDir,
        home: PathBuf,
        workspace: PathBuf,
        host: HostEnvironment,
        node: PathBuf,
        dsh: PathBuf,
        node_modules: PathBuf,
        node_root: PathBuf,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let directory = TestDir::new(label);
            let home = directory.dir("home");
            let workspace = directory.dir("workspace");

            let node_root = directory.path().join("node-dist");
            fs::create_dir_all(node_root.join("bin")).unwrap();
            fs::create_dir_all(node_root.join("lib/node_modules")).unwrap();
            let node = node_root.join("bin/node");
            write_executable(&node, "#!/bin/sh\nprintf 'v27.0.0\\n'\n");

            let node_modules = directory.path().join("dsh-install/node_modules");
            let package = node_modules.join("@deepseek-ai/dsh");
            fs::create_dir_all(package.join("lib")).unwrap();
            fs::create_dir_all(node_modules.join(".bin")).unwrap();
            let dsh = package.join("lib/bin.js");
            write_executable(
                &dsh,
                "#!/usr/bin/env node\nthrow new Error('DSH must not execute during discovery');\n",
            );
            symlink(
                "../@deepseek-ai/dsh/lib/bin.js",
                node_modules.join(".bin/dsh"),
            )
            .unwrap();
            fs::write(
                package.join("package.json"),
                "{\n  \"name\": \"@deepseek-ai/dsh\",\n  \"engines\": {\n    \"node\": \"^24.22.3 || >=26.13.1\"\n  }\n}\n",
            )
            .unwrap();

            let mut host = host_environment(&home);
            host.path =
                Some(env::join_paths([node_root.join("bin"), node_modules.join(".bin")]).unwrap());
            Self {
                directory,
                home,
                workspace,
                host,
                node,
                dsh,
                node_modules,
                node_root,
            }
        }

        fn context(&self) -> SessionContext {
            SessionContext::prepare(&self.workspace, &self.host, 1000)
                .expect("fixture context should be valid")
        }

        fn set_node_engine(&self, range: &str) {
            let package = self.node_modules.join("@deepseek-ai/dsh/package.json");
            fs::write(
                package,
                format!("{{\"engines\": {{\"node\": \"{range}\"}}}}"),
            )
            .unwrap();
        }

        fn install_npx_cache(&self, cache: &Path, key: &str) -> PathBuf {
            let node_modules = cache.join("_npx").join(key).join("node_modules");
            let package = node_modules.join("@deepseek-ai/dsh");
            fs::create_dir_all(package.join("lib")).unwrap();
            fs::create_dir_all(node_modules.join(".bin")).unwrap();
            write_executable(
                &package.join("lib/bin.js"),
                "#!/bin/sh\n# npx fixture must not execute during discovery\nexit 0\n",
            );
            symlink(
                "../@deepseek-ai/dsh/lib/bin.js",
                node_modules.join(".bin/dsh"),
            )
            .unwrap();
            fs::write(
                package.join("package.json"),
                "{\n  \"name\": \"@deepseek-ai/dsh\",\n  \"engines\": {\n    \"node\": \"^24.22.3 || >=26.13.1\"\n  }\n}\n",
            )
            .unwrap();
            node_modules.join(".bin/dsh")
        }
    }

    fn write_executable(path: &Path, contents: &str) {
        fs::write(path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn version(major: u64, minor: u64, patch: u64) -> Version {
        Version {
            major,
            minor,
            patch,
        }
    }

    #[test]
    fn resolves_node_and_dsh_without_mounting_parent_install_trees() {
        let fixture = Fixture::new("host-dsh-runtime");
        let runtime = resolve_runtime(&fixture.host, &fixture.context()).unwrap();

        let node = fs::canonicalize(&fixture.node).unwrap();
        let dsh = fs::canonicalize(&fixture.dsh).unwrap();
        assert_eq!(
            runtime.command_prefix(),
            &[node.into_os_string(), dsh.into_os_string()]
        );
        assert_eq!(runtime.source(), DshRuntimeSource::Path);

        let node_root = fs::canonicalize(&fixture.node_root).unwrap();
        let node_modules = fs::canonicalize(&fixture.node_modules).unwrap();
        assert!(
            runtime
                .mounts()
                .iter()
                .any(|mount| mount.target() == node_root)
        );
        assert!(
            runtime
                .mounts()
                .iter()
                .any(|mount| mount.target() == node_modules)
        );
        for mount in runtime.mounts() {
            assert_eq!(mount.access(), crate::session::MountAccess::ReadOnly);
            assert_ne!(mount.target(), fixture.home.as_path());
            assert_ne!(mount.target(), fixture.directory.path().join("dsh-install"));
        }

        let entries = runtime.path_entries();
        assert_eq!(
            entries.first().unwrap(),
            &fs::canonicalize(fixture.node_root.join("bin")).unwrap()
        );
        assert!(entries.contains(&fs::canonicalize(fixture.node_modules.join(".bin")).unwrap()));
        assert!(!runtime.environment().contains_key("PATH"));
        assert!(!runtime.environment().contains_key("DSH_AGENTS_HOME"));
    }

    #[test]
    fn falls_back_to_an_npx_cached_dsh_without_mounting_the_cache_root() {
        let fixture = Fixture::new("host-dsh-npx-cache");
        let npx_bin = fixture.install_npx_cache(&fixture.home.join(".npm"), "fixture");
        let mut host = fixture.host.clone();
        host.path = Some(fixture.node_root.join("bin").into_os_string());
        let context = SessionContext::prepare(&fixture.workspace, &host, 1000).unwrap();
        let runtime = resolve_runtime(&host, &context).unwrap();

        let expected = fs::canonicalize(&npx_bin).unwrap();
        assert_eq!(runtime.source(), DshRuntimeSource::NpxCache);
        assert_eq!(
            runtime.command_prefix().get(1).map(PathBuf::from),
            Some(expected.clone())
        );

        let node_modules =
            fs::canonicalize(fixture.home.join(".npm/_npx/fixture/node_modules")).unwrap();
        let npx_cache = fs::canonicalize(fixture.home.join(".npm")).unwrap();
        assert!(
            runtime
                .mounts()
                .iter()
                .any(|mount| mount.target() == node_modules)
        );
        for mount in runtime.mounts() {
            assert_eq!(mount.access(), crate::session::MountAccess::ReadOnly);
            assert_ne!(mount.target(), fixture.home.as_path());
            assert_ne!(mount.target(), npx_cache.as_path());
        }
        assert!(
            runtime
                .path_entries()
                .contains(&fs::canonicalize(node_modules.join(".bin")).unwrap())
        );
    }

    #[test]
    fn prefers_a_path_dsh_over_an_npx_cache_entry() {
        let fixture = Fixture::new("host-dsh-path-wins");
        fixture.install_npx_cache(&fixture.home.join(".npm"), "fixture");
        let runtime = resolve_runtime(&fixture.host, &fixture.context()).unwrap();

        assert_eq!(runtime.source(), DshRuntimeSource::Path);
        assert_eq!(
            runtime.command_prefix().get(1).map(PathBuf::from),
            Some(fs::canonicalize(&fixture.dsh).unwrap())
        );
    }

    #[test]
    fn uses_the_configured_npm_cache_and_picks_the_most_recent_dsh_entry() {
        use std::fs::FileTimes;
        use std::time::{Duration, UNIX_EPOCH};

        let fixture = Fixture::new("host-dsh-npm-cache");
        let cache = fixture.directory.path().join("custom-npm-cache");
        let older = fixture.install_npx_cache(&cache, "older");
        let newer = fixture.install_npx_cache(&cache, "newer");
        for (bin, seconds) in [(&older, 1_000), (&newer, 2_000)] {
            let package_json = bin
                .parent()
                .and_then(Path::parent)
                .unwrap()
                .join("@deepseek-ai/dsh/package.json");
            let file = fs::OpenOptions::new()
                .write(true)
                .open(package_json)
                .unwrap();
            file.set_times(
                FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)),
            )
            .unwrap();
        }

        let mut host = fixture.host.clone();
        host.path = Some(fixture.node_root.join("bin").into_os_string());
        host.npm_cache = Some(cache.into_os_string());
        let context = SessionContext::prepare(&fixture.workspace, &host, 1000).unwrap();
        let runtime = resolve_runtime(&host, &context).unwrap();

        assert_eq!(runtime.source(), DshRuntimeSource::NpxCache);
        assert_eq!(
            runtime.command_prefix().get(1).map(PathBuf::from),
            Some(fs::canonicalize(newer).unwrap())
        );
    }

    #[test]
    fn ignores_an_npx_cache_entry_not_installed_as_dsh() {
        let fixture = Fixture::new("host-dsh-npx-wrong-package");
        let node_modules = fixture.home.join(".npm/_npx/wrong/node_modules");
        let package = node_modules.join("@deepseek-ai/dsh");
        fs::create_dir_all(package.join("lib")).unwrap();
        fs::create_dir_all(node_modules.join(".bin")).unwrap();
        write_executable(
            &package.join("lib/bin.js"),
            "#!/bin/sh\n# wrong package fixture\nexit 0\n",
        );
        symlink(
            "../@deepseek-ai/dsh/lib/bin.js",
            node_modules.join(".bin/dsh"),
        )
        .unwrap();
        fs::write(
            package.join("package.json"),
            "{\"name\":\"some-other-package\",\"engines\":{\"node\":\">=26.13.1\"}}\n",
        )
        .unwrap();

        let mut host = fixture.host.clone();
        host.path = Some(fixture.node_root.join("bin").into_os_string());
        let context = SessionContext::prepare(&fixture.workspace, &host, 1000).unwrap();
        let error = resolve_runtime(&host, &context)
            .err()
            .expect("a non-DSH npx cache entry must not be used");
        assert!(error.to_string().contains("cannot find 'dsh'"), "{error}");
        assert!(error.to_string().contains("npx cache"), "{error}");
    }

    #[test]
    fn exposes_shared_agents_home_read_only_when_present() {
        let fixture = Fixture::new("host-dsh-agents");
        fs::create_dir_all(fixture.home.join(".agents/skills")).unwrap();
        let runtime = resolve_runtime(&fixture.host, &fixture.context()).unwrap();
        let expected = fs::canonicalize(fixture.home.join(".agents")).unwrap();
        let mount = runtime
            .mounts()
            .iter()
            .find(|mount| mount.target() == expected)
            .expect("shared agents home should be mounted");
        assert_eq!(mount.access(), crate::session::MountAccess::ReadOnly);
        assert_eq!(
            runtime.environment().get("DSH_AGENTS_HOME").unwrap(),
            expected.as_os_str()
        );
    }

    #[test]
    fn keeps_a_node_installed_under_home_from_mounting_home() {
        let fixture = Fixture::new("host-dsh-node-home");
        let bin = fixture.home.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(fixture.home.join("lib/node_modules")).unwrap();
        write_executable(&bin.join("node"), "#!/bin/sh\nprintf 'v27.0.0\\n'\n");
        let dsh_bin = fs::canonicalize(fixture.node_modules.join(".bin")).unwrap();
        let mut environment = fixture.host.clone();
        environment.path = Some(env::join_paths([&bin, dsh_bin.as_path()]).unwrap());
        let context = SessionContext::prepare(&fixture.workspace, &environment, 1000).unwrap();
        let runtime = resolve_runtime(&environment, &context).unwrap();
        assert!(
            runtime.mounts().iter().any(|mount| mount.target() == bin),
            "the safe bin-directory fallback should be exposed"
        );
        assert!(
            !runtime
                .mounts()
                .iter()
                .any(|mount| mount.target() == fixture.home)
        );
    }

    #[test]
    fn rejects_missing_or_incompatible_node_and_missing_dsh() {
        let fixture = Fixture::new("host-dsh-missing");
        let context = fixture.context();

        let mut missing_node = fixture.host.clone();
        missing_node.path = Some(fixture.node_modules.join(".bin").into_os_string());
        let error = resolve_runtime(&missing_node, &context)
            .err()
            .expect("missing Node should fail");
        assert!(error.to_string().contains("'node'"));

        let mut missing_dsh = fixture.host.clone();
        missing_dsh.path = Some(fixture.node_root.join("bin").into_os_string());
        let error = resolve_runtime(&missing_dsh, &context)
            .err()
            .expect("missing DSH should fail");
        assert!(error.to_string().contains("'dsh'"));

        fixture.set_node_engine(">=99.0.0");
        let error = resolve_runtime(&fixture.host, &context)
            .err()
            .expect("incompatible Node should fail");
        assert!(error.to_string().contains("does not satisfy"), "{error}");
    }

    #[test]
    fn refuses_a_relative_shared_agents_home() {
        let fixture = Fixture::new("host-dsh-relative-agents");
        let mut host = fixture.host.clone();
        host.dsh_agents_home = Some(OsString::from("relative/agents"));
        let context = SessionContext::prepare(&fixture.workspace, &host, 1000).unwrap();
        let error = resolve_runtime(&host, &context)
            .err()
            .expect("relative DSH_AGENTS_HOME should fail");
        assert!(error.to_string().contains("must be an absolute path"));
        assert!(error.to_string().contains("unset it"));
    }

    #[test]
    fn refuses_a_relative_dsh_home_with_seed_source_guidance() {
        let fixture = Fixture::new("host-dsh-relative-home");
        let mut host = fixture.host.clone();
        host.dsh_home = Some(OsString::from("relative/dsh"));
        let context = SessionContext::prepare(&fixture.workspace, &host, 1000).unwrap();

        let error =
            effective_host_dsh_home(&host, &context).expect_err("relative DSH_HOME should fail");
        assert!(error.to_string().contains("must be an absolute path"));
        assert!(error.to_string().contains("unset it"));
        assert!(error.to_string().contains("host home's .dsh"));
    }

    #[test]
    fn evaluates_the_declared_node_engine_range() {
        assert_eq!(
            parse_version_text("v27.0.0-alpha.0.0.0"),
            Some(version(27, 0, 0))
        );
        assert_eq!(
            node_satisfies_range(version(27, 0, 0), "^24.22.3 || >=26.13.1"),
            Some(true)
        );
        assert_eq!(
            node_satisfies_range(version(24, 22, 3), "^24.22.3 || >=26.13.1"),
            Some(true)
        );
        assert_eq!(
            node_satisfies_range(version(24, 22, 2), "^24.22.3 || >=26.13.1"),
            Some(false)
        );
        assert_eq!(
            node_satisfies_range(version(25, 0, 0), "^24.22.3 || >=26.13.1"),
            Some(false)
        );
        assert_eq!(
            node_satisfies_range(version(26, 13, 1), "^24.22.3 || >=26.13.1"),
            Some(true)
        );
        assert_eq!(
            node_satisfies_range(version(26, 13, 0), "^24.22.3 || >=26.13.1"),
            Some(false)
        );
        assert_eq!(node_satisfies_range(version(27, 0, 0), "not a range"), None);
        assert_eq!(
            node_satisfies_range(version(27, 0, 0), ">= 26.13.1"),
            Some(true)
        );
    }

    #[test]
    fn extracts_the_node_engine_from_package_json() {
        let text = "{\n  \"name\": \"@deepseek-ai/dsh\",\n  \"engines\": {\n    \"node\": \"^24.22.3 || >=26.13.1\"\n  }\n}\n";
        assert_eq!(
            extract_engines_node(text).as_deref(),
            Some("^24.22.3 || >=26.13.1")
        );
        assert_eq!(extract_engines_node("{\"engines\":{}}"), None);
        assert_eq!(extract_engines_node("{}"), None);
    }
}
