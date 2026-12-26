use crate::error::Error;
use crate::session::Session;
use std::fmt;
use std::process::{Command, Stdio};

mod bwrap;

pub use bwrap::BubblewrapBackend;

/// A backend's fully prepared launch, ready to replace the rustwrap process.
pub struct PreparedLaunch {
    command: Command,
}

impl fmt::Debug for PreparedLaunch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Command's Debug output includes its environment. DSH launches carry
        // API keys there, so never render the prepared command.
        formatter
            .debug_struct("PreparedLaunch")
            .finish_non_exhaustive()
    }
}

impl PreparedLaunch {
    /// Wrap a command and ensure the sandbox process inherits this process's
    /// standard streams.
    pub fn new(mut command: Command) -> Self {
        command
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        Self { command }
    }

    pub fn command(&self) -> &Command {
        &self.command
    }

    pub fn into_command(self) -> Command {
        self.command
    }
}

/// A swappable isolation implementation.
///
/// A backend receives a backend-neutral session and returns the process to
/// execute. It owns all isolation details; the CLI and session layers never
/// construct backend flags.
pub trait SandboxBackend {
    fn name(&self) -> &str;

    fn prepare(&self, session: &Session) -> Result<PreparedLaunch, Error>;
}

/// The known backends for this build.
pub struct BackendRegistry {
    backends: Vec<Box<dyn SandboxBackend>>,
}

impl BackendRegistry {
    /// Construct the production registry.
    pub fn builtin() -> Self {
        Self::new(vec![Box::new(BubblewrapBackend::new())])
    }

    /// Construct a registry from arbitrary implementations. This is the
    /// extension point for additional sandboxes and for test backends.
    pub fn new(backends: Vec<Box<dyn SandboxBackend>>) -> Self {
        Self { backends }
    }

    pub fn find(&self, name: &str) -> Option<&dyn SandboxBackend> {
        self.backends
            .iter()
            .find(|backend| backend.name() == name)
            .map(|backend| backend.as_ref())
    }

    pub fn names(&self) -> Vec<&str> {
        self.backends.iter().map(|backend| backend.name()).collect()
    }
}
