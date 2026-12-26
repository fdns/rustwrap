use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::Path;

/// Errors that prevent a sandboxed launch.
#[derive(Debug)]
pub enum Error {
    /// Invalid command-line usage. The caller may print the help hint.
    Usage(String),
    /// The invocation was understood but refused for safety or identity reasons.
    Refused(String),
    /// A backend could not prepare its sandbox.
    Backend(String),
    /// Replacing the process with the prepared launch failed.
    Launch {
        program: OsString,
        source: io::Error,
    },
}

impl Error {
    pub fn usage(message: impl Into<String>) -> Self {
        Self::Usage(message.into())
    }

    pub fn refused(message: impl Into<String>) -> Self {
        Self::Refused(message.into())
    }

    pub fn backend(message: impl Into<String>) -> Self {
        Self::Backend(message.into())
    }

    pub fn is_usage(&self) -> bool {
        matches!(self, Self::Usage(_))
    }

    /// Whether the read-only doctor report can help explain this failure.
    pub fn suggests_doctor(&self) -> bool {
        matches!(self, Self::Refused(_) | Self::Backend(_))
    }

    /// Process exit code used by the binary for this error.
    pub fn exit_code(&self) -> u8 {
        if self.is_usage() { 2 } else { 1 }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) | Self::Refused(message) | Self::Backend(message) => {
                formatter.write_str(message)
            }
            Self::Launch { program, source } => write!(
                formatter,
                "failed to launch '{}': {source}",
                Path::new(program).display()
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Launch { source, .. } => Some(source),
            _ => None,
        }
    }
}
