use crate::session::HostEnvironment;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

pub struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub fn new(label: &str) -> Self {
        let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rustwrap-unit-{label}-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create test directory");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn dir(&self, name: &str) -> PathBuf {
        let path = self.path.join(name);
        fs::create_dir_all(&path).expect("create test child directory");
        path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub fn host_environment(home: &Path) -> HostEnvironment {
    HostEnvironment {
        home: Some(home.as_os_str().to_os_string()),
        user: Some(OsString::from("rustwrap-test")),
        logname: Some(OsString::from("rustwrap-test")),
        shell: Some(OsString::from("/bin/sh")),
        term: Some(OsString::from("xterm")),
        lang: Some(OsString::from("C.UTF-8")),
        lc_all: None,
        lc_ctype: None,
        tz: None,
        path: None,
        xdg_state_home: None,
        dsh_home: None,
        dsh_agents_home: None,
        npm_cache: None,
        cargo_home: None,
        rustup_home: None,
        display: None,
        wayland_display: None,
        xauthority: None,
        xdg_runtime_dir: None,
        dsh_env: BTreeMap::new(),
    }
}
