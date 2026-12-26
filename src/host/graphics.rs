use crate::error::Error;
use crate::session::{
    BindMount, HostEnvironment, IpcPolicy, SessionContext, is_display_socket_path,
    is_graphics_device_target,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::FileTypeExt;
use std::path::{Component, Path, PathBuf};

const X11_SOCKET_DIR: &str = "/tmp/.X11-unix";
const X11_AUTHORITY_FILE: &str = ".Xauthority";
const SYSFS: &str = "/sys";
const DRM_DIR: &str = "/dev/dri";
const NVIDIA_CAPS_DIR: &str = "/dev/nvidia-caps";

/// Host graphics resources selected by the wrapper. The launch model turns
/// these into typed, validated mounts; this module never constructs backend
/// arguments.
pub struct GraphicsProvision {
    environment: BTreeMap<String, OsString>,
    mounts: Vec<BindMount>,
    ipc_policy: IpcPolicy,
    warnings: Vec<String>,
}

impl GraphicsProvision {
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn into_parts(
        self,
    ) -> (
        BTreeMap<String, OsString>,
        Vec<BindMount>,
        IpcPolicy,
        Vec<String>,
    ) {
        (
            self.environment,
            self.mounts,
            self.ipc_policy,
            self.warnings,
        )
    }

    #[cfg(test)]
    fn environment(&self) -> &BTreeMap<String, OsString> {
        &self.environment
    }

    #[cfg(test)]
    fn mounts(&self) -> &[BindMount] {
        &self.mounts
    }

    #[cfg(test)]
    fn ipc_policy(&self) -> IpcPolicy {
        self.ipc_policy
    }
}

/// Read-only view of the graphics candidates on the host.
///
/// Unlike [`provision`], this never turns the inventory into session mounts and
/// does not fail when nothing usable is present. Diagnostic callers use it to
/// report both available and unavailable resources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphicsInspection {
    gpu_devices: Vec<PathBuf>,
    x11_display: Option<OsString>,
    x11_socket: Option<PathBuf>,
    x11_authority: Option<PathBuf>,
    wayland_display: Option<OsString>,
    wayland_socket: Option<PathBuf>,
    warnings: Vec<String>,
}

impl GraphicsInspection {
    pub fn gpu_devices(&self) -> &[PathBuf] {
        &self.gpu_devices
    }

    pub fn x11_display(&self) -> Option<&OsStr> {
        self.x11_display.as_deref()
    }

    pub fn x11_socket(&self) -> Option<&Path> {
        self.x11_socket.as_deref()
    }

    pub fn x11_authority(&self) -> Option<&Path> {
        self.x11_authority.as_deref()
    }

    pub fn wayland_display(&self) -> Option<&OsStr> {
        self.wayland_display.as_deref()
    }

    pub fn wayland_socket(&self) -> Option<&Path> {
        self.wayland_socket.as_deref()
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn usable(&self) -> bool {
        !self.gpu_devices.is_empty() || self.x11_socket.is_some() || self.wayland_socket.is_some()
    }
}

/// Discover host GPU/display resources and plan their exposure.
///
/// The caller invokes this only when `--graphics` was requested. The function
/// fails closed when no usable resource was found, so the flag can never
/// silently turn into a no-op.
pub fn provision(
    host: &HostEnvironment,
    context: &SessionContext,
) -> Result<GraphicsProvision, Error> {
    plan(scan(host, context))
}

/// Inspect graphics candidates without creating a session or modifying state.
pub fn inspect(host: &HostEnvironment, context: &SessionContext) -> GraphicsInspection {
    let inventory = scan(host, context);
    let mut x11_display = None;
    let mut x11_socket = None;
    let mut x11_authority = None;
    if let Some(x11) = inventory.x11 {
        x11_display = Some(x11.display);
        x11_socket = Some(x11.socket);
        x11_authority = x11.authority;
    }
    let mut wayland_display = None;
    let mut wayland_socket = None;
    if let Some(wayland) = inventory.wayland {
        wayland_display = Some(wayland.display);
        wayland_socket = Some(wayland.socket);
    }
    GraphicsInspection {
        gpu_devices: inventory.gpu_devices,
        x11_display,
        x11_socket,
        x11_authority,
        wayland_display,
        wayland_socket,
        warnings: inventory.warnings,
    }
}

#[derive(Default)]
struct Inventory {
    gpu_devices: Vec<PathBuf>,
    sysfs: Option<PathBuf>,
    x11: Option<X11Resource>,
    wayland: Option<WaylandResource>,
    warnings: Vec<String>,
}

struct X11Resource {
    display: OsString,
    socket: PathBuf,
    authority: Option<PathBuf>,
}

struct WaylandResource {
    display: OsString,
    socket: PathBuf,
    runtime_dir: Option<PathBuf>,
}

fn plan(inventory: Inventory) -> Result<GraphicsProvision, Error> {
    let mut environment = BTreeMap::new();
    let mut mounts = Vec::new();

    if !inventory.gpu_devices.is_empty() {
        for device in &inventory.gpu_devices {
            mounts.push(BindMount::device(device, device));
        }
        if let Some(sysfs) = &inventory.sysfs {
            mounts.push(BindMount::kernel_read_only(sysfs, sysfs));
        }
    }

    let mut shared_ipc = false;
    if let Some(x11) = &inventory.x11 {
        if is_forbidden_display_socket(&x11.socket) || !is_display_socket_path(&x11.socket) {
            return Err(Error::backend(format!(
                "refusing to expose X11 socket '{}': not an approved display socket path",
                x11.socket.display()
            )));
        }
        mounts.push(BindMount::socket(&x11.socket, &x11.socket));
        if let Some(authority) = &x11.authority {
            mounts.push(BindMount::read_only(authority, authority));
            environment.insert(
                "XAUTHORITY".to_owned(),
                authority.as_os_str().to_os_string(),
            );
        }
        environment.insert("DISPLAY".to_owned(), x11.display.clone());
        shared_ipc = true;
    }

    if let Some(wayland) = &inventory.wayland {
        if is_forbidden_display_socket(&wayland.socket) || !is_display_socket_path(&wayland.socket)
        {
            return Err(Error::backend(format!(
                "refusing to expose Wayland socket '{}': not an approved display socket path",
                wayland.socket.display()
            )));
        }
        mounts.push(BindMount::socket(&wayland.socket, &wayland.socket));
        environment.insert("WAYLAND_DISPLAY".to_owned(), wayland.display.clone());
        if let Some(runtime_dir) = &wayland.runtime_dir {
            environment.insert(
                "XDG_RUNTIME_DIR".to_owned(),
                runtime_dir.as_os_str().to_os_string(),
            );
        }
    }

    if inventory.gpu_devices.is_empty() && inventory.x11.is_none() && inventory.wayland.is_none() {
        let mut message = String::from(
            "cannot expose host graphics: no usable GPU device or display transport was found",
        );
        if !inventory.warnings.is_empty() {
            message.push_str("; ");
            message.push_str(&inventory.warnings.join("; "));
        }
        return Err(Error::backend(message));
    }

    Ok(GraphicsProvision {
        environment,
        mounts,
        ipc_policy: if shared_ipc {
            IpcPolicy::SharedForX11
        } else {
            IpcPolicy::Private
        },
        warnings: inventory.warnings,
    })
}

fn scan(host: &HostEnvironment, context: &SessionContext) -> Inventory {
    let mut inventory = Inventory::default();
    scan_gpu(&mut inventory);
    inventory.x11 = scan_x11(host, context, &mut inventory.warnings);
    inventory.wayland = scan_wayland(host, &mut inventory.warnings);
    inventory
}

fn scan_gpu(inventory: &mut Inventory) {
    let mut devices = BTreeSet::new();
    let mut dri_dir_seen = false;

    // Expose approved GPU nodes individually instead of mounting /dev/dri or
    // /dev/nvidia-caps wholesale. This keeps by-path links and unrelated
    // directory contents out of the sandbox.
    match fs::read_dir(DRM_DIR) {
        Ok(entries) => {
            dri_dir_seen = true;
            for entry in entries.flatten() {
                let path = entry.path();
                if is_graphics_device_target(&path)
                    && entry
                        .file_type()
                        .is_ok_and(|file_type| file_type.is_char_device())
                {
                    devices.insert(path);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => inventory.warnings.push(format!(
            "cannot inspect the host DRM device directory '{DRM_DIR}': {error}"
        )),
    }

    scan_nvidia_devices(inventory, &mut devices);
    scan_nvidia_caps(inventory, &mut devices);

    let has_dri_node = devices
        .iter()
        .any(|device| device.starts_with(Path::new(DRM_DIR)));
    if dri_dir_seen && !has_dri_node {
        inventory.warnings.push(format!(
            "host '{DRM_DIR}' exists but contains no approved DRM character devices"
        ));
    }

    if devices.is_empty() {
        if gpu_hardware_present() {
            inventory.warnings.push(
                "GPU hardware or driver support appears present, but no accessible DRM/NVIDIA \
                 device nodes were found; GPU access is unavailable"
                    .to_owned(),
            );
        }
        return;
    }

    inventory.gpu_devices = devices.into_iter().collect();
    if Path::new(SYSFS).is_dir() {
        inventory.sysfs = Some(PathBuf::from(SYSFS));
    } else {
        inventory.warnings.push(format!(
            "GPU device nodes are available, but host '{SYSFS}' is missing; driver discovery may \
             be incomplete"
        ));
    }
}

fn scan_nvidia_devices(inventory: &mut Inventory, devices: &mut BTreeSet<PathBuf>) {
    match fs::read_dir("/dev") {
        Ok(entries) => {
            for entry in entries.flatten() {
                let path = entry.path();
                if is_graphics_device_target(&path)
                    && entry
                        .file_type()
                        .is_ok_and(|file_type| file_type.is_char_device())
                {
                    devices.insert(path);
                }
            }
        }
        Err(error) => inventory.warnings.push(format!(
            "cannot inspect the host '/dev' directory for NVIDIA devices: {error}"
        )),
    }
}

fn scan_nvidia_caps(inventory: &mut Inventory, devices: &mut BTreeSet<PathBuf>) {
    match fs::read_dir(NVIDIA_CAPS_DIR) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let path = entry.path();
                if is_graphics_device_target(&path)
                    && entry
                        .file_type()
                        .is_ok_and(|file_type| file_type.is_char_device())
                {
                    devices.insert(path);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => inventory.warnings.push(format!(
            "cannot inspect the host NVIDIA capabilities directory '{NVIDIA_CAPS_DIR}': {error}"
        )),
    }
}

fn gpu_hardware_present() -> bool {
    if Path::new("/proc/driver/nvidia/version").is_file() {
        return true;
    }
    fs::read_dir("/sys/class/drm").is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("card") || name.starts_with("renderD")
        })
    })
}

fn scan_x11(
    host: &HostEnvironment,
    context: &SessionContext,
    warnings: &mut Vec<String>,
) -> Option<X11Resource> {
    let display = host.display.as_deref()?;
    let number = match local_x11_display_number(display) {
        Ok(number) => number,
        Err(reason) => {
            warnings.push(format!("DISPLAY is set, but X11 is unavailable: {reason}"));
            return None;
        }
    };

    let socket = PathBuf::from(X11_SOCKET_DIR).join(format!("X{number}"));
    if !is_unix_socket(&socket) {
        warnings.push(format!(
            "DISPLAY is set, but host X11 socket '{}' is not an available Unix socket",
            socket.display()
        ));
        return None;
    }

    let authority = match find_x11_authority(host, context.home()) {
        Ok(Some(authority)) => Some(authority),
        Ok(None) => {
            warnings.push(format!(
                "X11 socket '{}' is available, but no XAUTHORITY file was found; X11 clients may \
                 fail to authenticate",
                socket.display()
            ));
            None
        }
        Err(reason) => {
            warnings.push(format!(
                "X11 socket '{}' is available, but {reason}; X11 clients may fail to authenticate",
                socket.display()
            ));
            None
        }
    };

    Some(X11Resource {
        display: host.display.clone()?,
        socket,
        authority,
    })
}

fn local_x11_display_number(display: &OsStr) -> Result<u32, String> {
    let display = display
        .to_str()
        .ok_or_else(|| "DISPLAY is not valid UTF-8".to_owned())?;
    let (host, rest) = display
        .split_once(':')
        .ok_or_else(|| format!("DISPLAY '{display}' is not a local Unix display"))?;
    if !host.is_empty() && host != "unix" {
        return Err(format!(
            "DISPLAY '{display}' refers to remote host '{host}', not a local Unix display"
        ));
    }

    let (number, screen) = match rest.split_once('.') {
        Some((number, screen)) => (number, Some(screen)),
        None => (rest, None),
    };
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("DISPLAY '{display}' has an invalid display number"));
    }
    if let Some(screen) = screen
        && (screen.is_empty() || !screen.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err(format!("DISPLAY '{display}' has an invalid screen number"));
    }
    let number = number
        .parse::<u32>()
        .ok()
        .filter(|number| *number <= 65_535)
        .ok_or_else(|| format!("DISPLAY '{display}' has an out-of-range display number"))?;
    Ok(number)
}

fn find_x11_authority(host: &HostEnvironment, home: &Path) -> Result<Option<PathBuf>, String> {
    if let Some(raw) = host.xauthority.as_deref() {
        let path = PathBuf::from(raw);
        if !path.is_absolute() {
            return Err(format!(
                "configured XAUTHORITY '{}' is not an absolute path",
                path.display()
            ));
        }
        return authority_if_regular(&path).map(Some);
    }

    let fallback = home.join(X11_AUTHORITY_FILE);
    match fs::metadata(&fallback) {
        Ok(metadata) if metadata.is_file() => Ok(Some(fallback)),
        Ok(_) => Err(format!(
            "fallback XAUTHORITY '{}' is not a regular file",
            fallback.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "cannot inspect fallback XAUTHORITY '{}': {error}",
            fallback.display()
        )),
    }
}

fn authority_if_regular(path: &Path) -> Result<PathBuf, String> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(path.to_path_buf()),
        Ok(_) => Err(format!(
            "XAUTHORITY '{}' is not a regular file",
            path.display()
        )),
        Err(error) => Err(format!(
            "no regular file is available at XAUTHORITY '{}' ({error})",
            path.display()
        )),
    }
}

fn scan_wayland(host: &HostEnvironment, warnings: &mut Vec<String>) -> Option<WaylandResource> {
    let display = host.wayland_display.as_deref()?;
    let runtime_dir = match host.xdg_runtime_dir.as_deref() {
        Some(raw) if !raw.is_empty() => {
            let path = PathBuf::from(raw);
            if path.is_absolute() {
                Some(path)
            } else {
                warnings.push(format!(
                    "ignoring XDG_RUNTIME_DIR '{}' because it is not absolute",
                    path.display()
                ));
                None
            }
        }
        _ => None,
    };

    let (socket, runtime_dir) = match resolve_wayland_display(display, runtime_dir.as_deref()) {
        Ok(resolved) => resolved,
        Err(reason) => {
            warnings.push(format!(
                "WAYLAND_DISPLAY is set, but Wayland is unavailable: {reason}"
            ));
            return None;
        }
    };

    if is_forbidden_display_socket(&socket) {
        warnings.push(format!(
            "WAYLAND_DISPLAY resolves to '{}', which is a known non-display runtime socket and \
             will not be exposed",
            socket.display()
        ));
        return None;
    }
    if !is_display_socket_path(&socket) {
        warnings.push(format!(
            "WAYLAND_DISPLAY resolves to '{}', which is not a Wayland display socket name \
             (expected a basename like 'wayland-0'); it will not be exposed",
            socket.display()
        ));
        return None;
    }
    if !is_unix_socket(&socket) {
        warnings.push(format!(
            "WAYLAND_DISPLAY is set, but '{}' is not an available Unix socket",
            socket.display()
        ));
        return None;
    }

    Some(WaylandResource {
        display: host.wayland_display.clone()?,
        socket,
        runtime_dir,
    })
}

fn resolve_wayland_display(
    display: &OsStr,
    runtime_dir: Option<&Path>,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    let display_path = Path::new(display);
    if display_path.is_absolute() {
        if !is_clean_absolute(display_path) {
            return Err(format!(
                "absolute WAYLAND_DISPLAY '{}' contains parent or redundant components",
                display_path.display()
            ));
        }
        return Ok((
            display_path.to_path_buf(),
            runtime_dir.map(Path::to_path_buf),
        ));
    }

    let mut components = display_path.components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => {}
        _ => {
            return Err(format!(
                "WAYLAND_DISPLAY '{}' must be a single socket name or an absolute path",
                display_path.display()
            ));
        }
    }

    let runtime_dir = runtime_dir.ok_or_else(|| {
        format!(
            "relative WAYLAND_DISPLAY '{}' requires an absolute XDG_RUNTIME_DIR",
            display_path.display()
        )
    })?;
    if !runtime_dir.is_absolute() {
        return Err(format!(
            "XDG_RUNTIME_DIR '{}' is not absolute",
            runtime_dir.display()
        ));
    }
    Ok((
        runtime_dir.join(display_path),
        Some(runtime_dir.to_path_buf()),
    ))
}

fn is_forbidden_display_socket(path: &Path) -> bool {
    if path.starts_with("/run/dbus")
        || path.starts_with("/run/systemd")
        || path.starts_with("/run/pipewire")
    {
        return true;
    }
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return true;
    };
    if matches!(name, "bus" | "private" | "systemd" | "system_bus_socket")
        || name.starts_with("pipewire-")
        || name.starts_with("dbus-")
    {
        return true;
    }
    matches!(
        path.parent()
            .and_then(Path::file_name)
            .and_then(OsStr::to_str),
        Some("pulse") | Some("at-spi") | Some("pipewire")
    )
}

fn is_clean_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
}

fn is_unix_socket(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{MountAccess, MountKind};
    use crate::test_support::{TestDir, host_environment};

    fn inventory_with_gpu() -> Inventory {
        Inventory {
            gpu_devices: vec![
                PathBuf::from("/dev/dri/card0"),
                PathBuf::from("/dev/dri/renderD128"),
                PathBuf::from("/dev/nvidiactl"),
                PathBuf::from("/dev/nvidia0"),
            ],
            sysfs: Some(PathBuf::from("/sys")),
            ..Inventory::default()
        }
    }

    fn x11_resource() -> X11Resource {
        X11Resource {
            display: OsString::from(":0"),
            socket: PathBuf::from("/tmp/.X11-unix/X0"),
            authority: Some(PathBuf::from("/run/user/1000/xauth-test")),
        }
    }

    fn wayland_resource() -> WaylandResource {
        WaylandResource {
            display: OsString::from("wayland-1"),
            socket: PathBuf::from("/run/user/1000/wayland-1"),
            runtime_dir: Some(PathBuf::from("/run/user/1000")),
        }
    }

    #[test]
    fn gpu_only_exposes_only_approved_devices_and_sysfs() {
        let provision = plan(inventory_with_gpu()).expect("GPU plan");
        assert!(provision.environment().is_empty());
        assert_eq!(provision.ipc_policy(), IpcPolicy::Private);
        assert!(provision.warnings().is_empty());
        let device_targets = provision
            .mounts()
            .iter()
            .filter(|mount| mount.kind() == MountKind::Device)
            .map(|mount| mount.target().to_path_buf())
            .collect::<Vec<_>>();
        assert_eq!(
            device_targets,
            vec![
                PathBuf::from("/dev/dri/card0"),
                PathBuf::from("/dev/dri/renderD128"),
                PathBuf::from("/dev/nvidiactl"),
                PathBuf::from("/dev/nvidia0")
            ]
        );
        assert_eq!(provision.mounts().len(), 5);
        assert_eq!(provision.mounts()[4].kind(), MountKind::KernelFs);
        assert_eq!(provision.mounts()[4].target(), Path::new("/sys"));
        assert_eq!(provision.mounts()[4].access(), MountAccess::ReadOnly);
    }

    #[test]
    fn dri_only_gpu_plan_exposes_no_display_or_ipc_sharing() {
        let inventory = Inventory {
            gpu_devices: vec![PathBuf::from("/dev/dri/renderD128")],
            sysfs: Some(PathBuf::from("/sys")),
            ..Inventory::default()
        };
        let provision = plan(inventory).expect("DRI-only plan");
        assert!(provision.environment().is_empty());
        assert_eq!(provision.ipc_policy(), IpcPolicy::Private);
        assert!(
            provision
                .mounts()
                .iter()
                .any(|mount| mount.kind() == MountKind::Device
                    && mount.target() == Path::new("/dev/dri/renderD128"))
        );
        assert!(provision.mounts().iter().any(
            |mount| mount.kind() == MountKind::KernelFs && mount.target() == Path::new("/sys")
        ));
    }

    #[test]
    fn nvidia_devices_are_exposed_without_system_helpers() {
        let inventory = Inventory {
            gpu_devices: vec![
                PathBuf::from("/dev/nvidiactl"),
                PathBuf::from("/dev/nvidia-modeset"),
                PathBuf::from("/dev/nvidia-uvm"),
                PathBuf::from("/dev/nvidia-caps/nvidia-cap1"),
            ],
            sysfs: Some(PathBuf::from("/sys")),
            ..Inventory::default()
        };
        let provision = plan(inventory).expect("NVIDIA plan");
        let devices = provision
            .mounts()
            .iter()
            .filter(|mount| mount.kind() == MountKind::Device)
            .map(|mount| mount.target().to_path_buf())
            .collect::<Vec<_>>();
        assert_eq!(devices.len(), 4);
        assert!(devices.contains(&PathBuf::from("/dev/nvidia-caps/nvidia-cap1")));
        assert!(
            !provision
                .mounts()
                .iter()
                .any(|mount| mount.target() == Path::new("/dev/nvidia-caps"))
        );
    }

    #[test]
    fn x11_only_shares_ipc_and_exposes_the_auth_file() {
        let inventory = Inventory {
            x11: Some(x11_resource()),
            ..Inventory::default()
        };
        let provision = plan(inventory).expect("X11 plan");
        assert_eq!(provision.ipc_policy(), IpcPolicy::SharedForX11);
        assert_eq!(
            provision
                .environment()
                .get("DISPLAY")
                .map(OsString::as_os_str),
            Some(OsStr::new(":0"))
        );
        assert_eq!(
            provision
                .environment()
                .get("XAUTHORITY")
                .map(OsString::as_os_str),
            Some(OsStr::new("/run/user/1000/xauth-test"))
        );
        assert!(!provision.environment().contains_key("WAYLAND_DISPLAY"));
        assert!(!provision.environment().contains_key("XDG_RUNTIME_DIR"));
        let socket = provision
            .mounts()
            .iter()
            .find(|mount| mount.kind() == MountKind::Socket)
            .expect("X11 socket mount");
        assert_eq!(socket.target(), Path::new("/tmp/.X11-unix/X0"));
        assert_eq!(socket.access(), MountAccess::ReadOnly);
    }

    #[test]
    fn wayland_only_keeps_ipc_private_and_never_mounts_the_runtime_directory() {
        let inventory = Inventory {
            wayland: Some(wayland_resource()),
            ..Inventory::default()
        };
        let provision = plan(inventory).expect("Wayland plan");
        assert_eq!(provision.ipc_policy(), IpcPolicy::Private);
        assert_eq!(
            provision
                .environment()
                .get("WAYLAND_DISPLAY")
                .map(OsString::as_os_str),
            Some(OsStr::new("wayland-1"))
        );
        assert_eq!(
            provision
                .environment()
                .get("XDG_RUNTIME_DIR")
                .map(OsString::as_os_str),
            Some(OsStr::new("/run/user/1000"))
        );
        assert!(!provision.environment().contains_key("DISPLAY"));
        let mounts = provision.mounts();
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].kind(), MountKind::Socket);
        assert_eq!(mounts[0].target(), Path::new("/run/user/1000/wayland-1"));
        assert_ne!(mounts[0].target(), Path::new("/run/user/1000"));
    }

    #[test]
    fn x11_and_wayland_together_share_ipc_for_x11() {
        let inventory = Inventory {
            x11: Some(x11_resource()),
            wayland: Some(wayland_resource()),
            ..Inventory::default()
        };
        let provision = plan(inventory).expect("combined display plan");
        assert_eq!(provision.ipc_policy(), IpcPolicy::SharedForX11);
        assert!(provision.environment().contains_key("DISPLAY"));
        assert!(provision.environment().contains_key("WAYLAND_DISPLAY"));
        assert!(
            provision
                .mounts()
                .iter()
                .any(|mount| mount.target() == Path::new("/tmp/.X11-unix/X0"))
        );
        assert!(
            provision
                .mounts()
                .iter()
                .any(|mount| mount.target() == Path::new("/run/user/1000/wayland-1"))
        );
    }

    #[test]
    fn no_usable_resource_is_an_error_and_keeps_the_diagnostics() {
        let inventory = Inventory {
            warnings: vec!["DISPLAY is set, but host X11 socket is missing".to_owned()],
            ..Inventory::default()
        };
        let error = plan(inventory).err().expect("no graphics resources");
        let message = error.to_string();
        assert!(message.contains("cannot expose host graphics"), "{message}");
        assert!(message.contains("X11 socket is missing"), "{message}");
    }

    #[test]
    fn inventory_plan_refuses_non_display_socket_resources() {
        let bad_wayland = Inventory {
            wayland: Some(WaylandResource {
                display: OsString::from("docker.sock"),
                socket: PathBuf::from("/run/docker.sock"),
                runtime_dir: Some(PathBuf::from("/run")),
            }),
            ..Inventory::default()
        };
        let error = plan(bad_wayland).err().expect("bad Wayland socket");
        assert!(
            error
                .to_string()
                .contains("not an approved display socket path"),
            "{error}"
        );

        let bad_x11 = Inventory {
            x11: Some(X11Resource {
                display: OsString::from(":0"),
                socket: PathBuf::from("/run/user/1000/X0"),
                authority: None,
            }),
            ..Inventory::default()
        };
        let error = plan(bad_x11).err().expect("bad X11 socket");
        assert!(
            error
                .to_string()
                .contains("not an approved display socket path"),
            "{error}"
        );

        let blocked_runtime_socket = Inventory {
            wayland: Some(WaylandResource {
                display: OsString::from("wayland-1"),
                socket: PathBuf::from("/run/dbus/wayland-1"),
                runtime_dir: None,
            }),
            ..Inventory::default()
        };
        let error = plan(blocked_runtime_socket)
            .err()
            .expect("blocked runtime socket");
        assert!(
            error
                .to_string()
                .contains("not an approved display socket path"),
            "{error}"
        );
    }

    #[test]
    fn plans_never_expose_broad_device_or_runtime_trees() {
        let inventory = Inventory {
            gpu_devices: inventory_with_gpu().gpu_devices,
            sysfs: Some(PathBuf::from("/sys")),
            x11: Some(x11_resource()),
            wayland: Some(wayland_resource()),
            ..Inventory::default()
        };
        let provision = plan(inventory).expect("combined plan");
        for mount in provision.mounts() {
            assert_ne!(mount.target(), Path::new("/dev"));
            assert_ne!(mount.target(), Path::new("/dev/shm"));
            assert_ne!(mount.target(), Path::new("/dev/input"));
            assert_ne!(mount.target(), Path::new("/run/user"));
            assert_ne!(mount.target(), Path::new("/run/user/1000"));
            if mount.kind() == MountKind::Device {
                assert!(
                    is_graphics_device_target(mount.target()),
                    "device target {}",
                    mount.target().display()
                );
            }
            if mount.kind() == MountKind::Socket {
                assert!(
                    mount.target().starts_with("/tmp/.X11-unix")
                        || mount.target().starts_with("/run/user/1000")
                );
            }
        }
    }

    #[test]
    fn parses_local_x11_display_syntax() {
        assert_eq!(local_x11_display_number(OsStr::new(":0")), Ok(0));
        assert_eq!(local_x11_display_number(OsStr::new("unix:12.0")), Ok(12));
        assert_eq!(local_x11_display_number(OsStr::new(":7.3")), Ok(7));
        for invalid in [
            "remote:0",
            "localhost:0",
            "unix",
            ":",
            ":abc",
            ":0.0.0",
            ":70000",
        ] {
            assert!(
                local_x11_display_number(OsStr::new(invalid)).is_err(),
                "{invalid} should be rejected"
            );
        }
    }

    #[test]
    fn resolves_relative_and_absolute_wayland_sockets() {
        let runtime = Path::new("/run/user/1000");
        let (socket, env_runtime) =
            resolve_wayland_display(OsStr::new("wayland-1"), Some(runtime)).unwrap();
        assert_eq!(socket, runtime.join("wayland-1"));
        assert_eq!(env_runtime.as_deref(), Some(runtime));

        let absolute = Path::new("/tmp/wayland-custom");
        let (socket, env_runtime) =
            resolve_wayland_display(absolute.as_os_str(), Some(runtime)).unwrap();
        assert_eq!(socket, absolute);
        assert_eq!(env_runtime.as_deref(), Some(runtime));

        assert!(resolve_wayland_display(OsStr::new("wayland-1"), None).is_err());
        assert!(resolve_wayland_display(OsStr::new("../wayland-1"), Some(runtime)).is_err());
        assert!(resolve_wayland_display(OsStr::new("sub/wayland-1"), Some(runtime)).is_err());
        assert!(resolve_wayland_display(OsStr::new("/tmp/../run/wayland"), Some(runtime)).is_err());
    }

    #[test]
    fn wayland_selection_requires_a_display_shaped_socket_name() {
        use std::os::unix::net::UnixListener;

        let directory = TestDir::new("graphics-wayland-names");
        let home = directory.dir("home");
        let runtime = directory.dir("runtime");
        let names = [
            "docker.sock",
            "ssh-agent.sock",
            "custom-display",
            "wayland-test",
        ];
        let _listeners: Vec<UnixListener> = names
            .iter()
            .map(|name| UnixListener::bind(runtime.join(name)).unwrap())
            .collect();

        let mut host = host_environment(&home);
        host.xdg_runtime_dir = Some(runtime.clone().into_os_string());

        for name in ["docker.sock", "ssh-agent.sock", "custom-display"] {
            host.wayland_display = Some(OsString::from(name));
            let mut warnings = Vec::new();
            assert!(
                scan_wayland(&host, &mut warnings).is_none(),
                "WAYLAND_DISPLAY={name} must be refused"
            );
            assert!(
                warnings
                    .iter()
                    .any(|warning| warning.contains("not a Wayland display socket name")),
                "missing non-display warning for {name}: {warnings:?}"
            );

            host.wayland_display = Some(runtime.join(name).into_os_string());
            let mut warnings = Vec::new();
            assert!(
                scan_wayland(&host, &mut warnings).is_none(),
                "absolute WAYLAND_DISPLAY for {name} must be refused"
            );
            assert!(
                warnings
                    .iter()
                    .any(|warning| warning.contains("not a Wayland display socket name")),
                "missing absolute non-display warning for {name}: {warnings:?}"
            );
        }

        host.wayland_display = Some(OsString::from("wayland-test"));
        let mut warnings = Vec::new();
        let selected =
            scan_wayland(&host, &mut warnings).expect("wayland-test is a display socket");
        assert_eq!(selected.socket, runtime.join("wayland-test"));
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

        host.wayland_display = Some(runtime.join("wayland-test").into_os_string());
        let mut warnings = Vec::new();
        let selected = scan_wayland(&host, &mut warnings)
            .expect("absolute wayland-test remains a supported display socket");
        assert_eq!(selected.socket, runtime.join("wayland-test"));
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[test]
    fn refuses_known_non_display_runtime_sockets() {
        for path in [
            "/run/user/1000/bus",
            "/run/user/1000/pipewire-0",
            "/run/user/1000/pulse/native",
            "/run/user/1000/at-spi/bus",
            "/run/dbus/system_bus_socket",
            "/run/systemd/private",
            "/run/user/1000/systemd/private",
        ] {
            assert!(
                is_forbidden_display_socket(Path::new(path)),
                "{path} should be refused"
            );
        }
        for path in [
            "/run/user/1000/wayland-1",
            "/tmp/.X11-unix/X0",
            "/tmp/wayland-custom",
        ] {
            assert!(
                !is_forbidden_display_socket(Path::new(path)),
                "{path} should be allowed"
            );
        }
    }

    #[test]
    fn finds_xauthority_from_env_or_home_fallback() {
        let directory = TestDir::new("graphics-xauth");
        let home = directory.dir("home");
        let home_auth = home.join(".Xauthority");
        fs::write(&home_auth, "not-real-auth-data").unwrap();

        let mut host = host_environment(&home);
        assert_eq!(
            find_x11_authority(&host, &home).unwrap(),
            Some(home_auth.clone())
        );

        let explicit = directory.path().join("xauth-explicit");
        fs::write(&explicit, "not-real-auth-data").unwrap();
        host.xauthority = Some(explicit.clone().into_os_string());
        assert_eq!(
            find_x11_authority(&host, &home).unwrap(),
            Some(explicit.clone())
        );

        host.xauthority = Some(directory.path().join("missing").into_os_string());
        assert!(find_x11_authority(&host, &home).is_err());

        fs::remove_file(&home_auth).unwrap();
        let host = host_environment(&home);
        assert_eq!(find_x11_authority(&host, &home).unwrap(), None);
    }
}
