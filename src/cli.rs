use crate::error::Error;
use std::ffi::OsString;

pub const DEFAULT_SANDBOX: &str = "bwrap";

pub const HELP: &str = "\
rw - run an AI agent or command in a sandbox

USAGE:
    rw [--sandbox bwrap] doctor
    rw [--sandbox bwrap] [--graphics] dsh [PROFILE] [ARGS...]
    rw [--sandbox bwrap] [--graphics] exec [--] COMMAND [ARGS...]

OPTIONS:
    --sandbox <NAME>   Sandbox backend to use (default: bwrap)
    --graphics         Expose host GPU/display resources for dsh or exec
    -h, --help         Print this help
    -V, --version      Print the version

DOCTOR:
    Print a read-only readiness report for the selected backend and current
    directory: workspace, DSH/Node, optional Rust, optional graphics, and DSH
    private state. It does not start DSH, open a browser, or seed state.
    Exits 0 when required checks pass, 1 when a required check fails, and 2
    for usage errors.

DSH:
    Run DeepSeek Harness inside the sandbox. With no arguments the Web profile
    is used and --port 0 and --no-open are added unless supplied. A leading
    profile name and all other DSH arguments are passed through to DSH.
    The Web URL is printed by DSH and can be opened in the host browser.
    DSH is resolved from PATH; when absent, an existing cached npx
    installation may be used. rw never invokes npx or installs packages.

GRAPHICS:
    Graphics access is off by default. --graphics exposes available GPU
    devices and the current host display. X11 also shares the host IPC
    namespace, which is required for MIT-SHM. Wayland, GPU-only, and all
    default sessions keep IPC private.

WORKSPACE:
    The current directory is the sandbox workspace and must be a project
    directory, not a system directory or the home directory itself.

Wrapper options must precede the subcommand. Arguments after 'exec' are
passed to the command unchanged; arguments after 'dsh' are DSH arguments.
";

/// A validated command-line invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    Run(RunCommand),
    Doctor(DoctorCommand),
    Help,
    Version,
}

/// Arguments for the read-only diagnostics command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorCommand {
    pub sandbox: String,
}

/// The arguments for one command launch inside the selected backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCommand {
    pub sandbox: String,
    pub graphics: bool,
    pub task: Task,
}

/// The operation to run inside the selected sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Task {
    Exec { command: Vec<OsString> },
    Dsh { args: Vec<OsString> },
}

/// Parse the process arguments, including the program name at position zero.
pub fn parse<I>(args: I) -> Result<Parsed, Error>
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    if args.is_empty() {
        return Err(Error::usage("no invocation was provided"));
    }

    let mut sandbox: Option<String> = None;
    let mut graphics = false;
    let mut index = 1;
    while index < args.len() {
        let argument = &args[index];

        if argument == "--help" || argument == "-h" {
            return Ok(Parsed::Help);
        }
        if argument == "--version" || argument == "-V" {
            return Ok(Parsed::Version);
        }

        if argument == "exec" {
            let mut command = args[index + 1..].to_vec();
            if command.first().is_some_and(|value| value == "--") {
                command.remove(0);
            }
            if command.is_empty() {
                return Err(Error::usage("missing command after 'exec'"));
            }
            return Ok(Parsed::Run(RunCommand {
                sandbox: sandbox.unwrap_or_else(|| DEFAULT_SANDBOX.to_owned()),
                graphics,
                task: Task::Exec { command },
            }));
        }

        if argument == "dsh" {
            return Ok(Parsed::Run(RunCommand {
                sandbox: sandbox.unwrap_or_else(|| DEFAULT_SANDBOX.to_owned()),
                graphics,
                task: Task::Dsh {
                    args: args[index + 1..].to_vec(),
                },
            }));
        }

        if argument == "doctor" {
            if graphics {
                return Err(Error::usage(
                    "'--graphics' applies only to 'dsh' and 'exec'",
                ));
            }
            if index + 1 != args.len() {
                return Err(Error::usage("'doctor' does not accept arguments"));
            }
            return Ok(Parsed::Doctor(DoctorCommand {
                sandbox: sandbox.unwrap_or_else(|| DEFAULT_SANDBOX.to_owned()),
            }));
        }

        if argument == "--graphics" {
            if graphics {
                return Err(Error::usage("'--graphics' may be given only once"));
            }
            graphics = true;
            index += 1;
            continue;
        }

        if argument == "--sandbox" {
            if sandbox.is_some() {
                return Err(Error::usage("'--sandbox' may be given only once"));
            }
            let value = args
                .get(index + 1)
                .ok_or_else(|| Error::usage("missing value for '--sandbox'"))?;
            let name = value
                .to_str()
                .ok_or_else(|| Error::usage("sandbox backend name must be valid UTF-8"))?;
            if name.is_empty() {
                return Err(Error::usage("sandbox backend name must not be empty"));
            }
            sandbox = Some(name.to_owned());
            index += 2;
            continue;
        }

        if let Some(argument) = argument.to_str()
            && let Some(name) = argument.strip_prefix("--sandbox=")
        {
            if sandbox.is_some() {
                return Err(Error::usage("'--sandbox' may be given only once"));
            }
            if name.is_empty() {
                return Err(Error::usage("sandbox backend name must not be empty"));
            }
            sandbox = Some(name.to_owned());
            index += 1;
            continue;
        }

        if argument
            .to_str()
            .is_some_and(|argument| argument.starts_with('-'))
        {
            return Err(Error::usage(format!(
                "unknown option '{}'",
                argument.to_string_lossy()
            )));
        }

        return Err(Error::usage(format!(
            "unknown command '{}'",
            argument.to_string_lossy()
        )));
    }

    Err(Error::usage(
        "missing command; expected 'doctor', 'dsh [ARGS...]', or 'exec [--] COMMAND [ARGS...]'",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_strs(args: &[&str]) -> Result<Parsed, Error> {
        parse(args.iter().map(OsString::from))
    }

    fn run(args: &[&str]) -> RunCommand {
        match parse_strs(args).expect("arguments should parse") {
            Parsed::Run(run) => run,
            other => panic!("expected a run, got {other:?}"),
        }
    }

    #[test]
    fn doctor_takes_only_the_wrapper_backend_option() {
        assert_eq!(
            parse_strs(&["rustwrap", "doctor"]).unwrap(),
            Parsed::Doctor(DoctorCommand {
                sandbox: "bwrap".to_owned(),
            })
        );
        assert_eq!(
            parse_strs(&["rustwrap", "--sandbox", "bwrap", "doctor"]).unwrap(),
            Parsed::Doctor(DoctorCommand {
                sandbox: "bwrap".to_owned(),
            })
        );
        assert_eq!(
            parse_strs(&["rustwrap", "--sandbox=bwrap", "doctor"]).unwrap(),
            Parsed::Doctor(DoctorCommand {
                sandbox: "bwrap".to_owned(),
            })
        );
        for args in [
            vec!["rustwrap", "--graphics", "doctor"],
            vec!["rustwrap", "doctor", "--help"],
            vec!["rustwrap", "doctor", "extra"],
        ] {
            assert!(
                parse_strs(&args).is_err(),
                "doctor arguments should be rejected: {args:?}"
            );
        }
        assert!(HELP.contains("rw [--sandbox bwrap] doctor"));
        assert!(HELP.contains("Exits 0 when required checks pass"));
        assert!(HELP.contains("rw never invokes npx or installs packages"));
    }

    #[test]
    fn defaults_to_bubblewrap() {
        let command = run(&["rustwrap", "exec", "printf", "%s", "hello"]);
        assert_eq!(command.sandbox, "bwrap");
        assert!(!command.graphics);
        assert_eq!(
            command.task,
            Task::Exec {
                command: ["printf", "%s", "hello"].map(OsString::from).to_vec(),
            }
        );
    }

    #[test]
    fn graphics_is_opt_in_and_not_forwarded_to_dsh() {
        let command = run(&["rustwrap", "--graphics", "exec", "true"]);
        assert!(command.graphics);
        assert_eq!(
            command.task,
            Task::Exec {
                command: vec![OsString::from("true")],
            }
        );

        let command = run(&["rustwrap", "--sandbox", "bwrap", "--graphics", "dsh"]);
        assert!(command.graphics);
        assert_eq!(command.task, Task::Dsh { args: Vec::new() });

        let command = run(&["rustwrap", "dsh", "--graphics"]);
        assert!(!command.graphics);
        assert_eq!(
            command.task,
            Task::Dsh {
                args: vec![OsString::from("--graphics")],
            }
        );

        let help = match parse_strs(&["rustwrap", "--help"]).unwrap() {
            Parsed::Help => HELP,
            other => panic!("expected help, got {other:?}"),
        };
        assert!(help.contains("--graphics"));
        assert!(parse_strs(&["rustwrap", "--graphics", "--graphics", "exec", "true"]).is_err());
    }

    #[test]
    fn accepts_explicit_sandbox_and_optional_separator() {
        let command = run(&[
            "rustwrap",
            "--sandbox",
            "bwrap",
            "exec",
            "--",
            "sh",
            "-c",
            "true",
        ]);
        assert_eq!(command.sandbox, "bwrap");
        assert_eq!(
            command.task,
            Task::Exec {
                command: ["sh", "-c", "true"].map(OsString::from).to_vec(),
            }
        );

        let command = run(&["rustwrap", "--sandbox=bwrap", "exec", "true"]);
        assert_eq!(command.sandbox, "bwrap");
        assert_eq!(
            command.task,
            Task::Exec {
                command: ["true"].map(OsString::from).to_vec(),
            }
        );
    }

    #[test]
    fn does_not_parse_options_after_exec() {
        let command = run(&[
            "rustwrap",
            "exec",
            "--sandbox",
            "not-a-wrapper-option",
            "--help",
        ]);
        assert_eq!(
            command.task,
            Task::Exec {
                command: ["--sandbox", "not-a-wrapper-option", "--help"]
                    .map(OsString::from)
                    .to_vec(),
            }
        );
    }

    #[test]
    fn a_separator_can_only_be_consumed_once() {
        let command = run(&["rustwrap", "exec", "--", "--", "value"]);
        assert_eq!(
            command.task,
            Task::Exec {
                command: ["--", "value"].map(OsString::from).to_vec(),
            }
        );
    }

    #[test]
    fn dsh_defaults_to_no_arguments_and_passes_everything_else_through() {
        let command = run(&["rustwrap", "dsh"]);
        assert_eq!(
            command.task,
            Task::Dsh {
                args: Vec::<OsString>::new()
            }
        );

        let command = run(&[
            "rustwrap",
            "dsh",
            "headless",
            "run the tests",
            "--help",
            "--sandbox",
            "ignored",
        ]);
        assert_eq!(
            command.task,
            Task::Dsh {
                args: vec![
                    "headless".into(),
                    "run the tests".into(),
                    "--help".into(),
                    "--sandbox".into(),
                    "ignored".into(),
                ],
            }
        );
    }

    #[test]
    fn help_and_version_are_supported() {
        assert_eq!(parse_strs(&["rustwrap", "--help"]).unwrap(), Parsed::Help);
        assert_eq!(parse_strs(&["rustwrap", "-h"]).unwrap(), Parsed::Help);
        assert_eq!(
            parse_strs(&["rustwrap", "--version"]).unwrap(),
            Parsed::Version
        );
        assert_eq!(
            parse_strs(&["rustwrap", "--sandbox", "bwrap", "dsh", "--version"]).unwrap(),
            Parsed::Run(RunCommand {
                sandbox: "bwrap".to_owned(),
                graphics: false,
                task: Task::Dsh {
                    args: vec!["--version".into()],
                },
            })
        );
    }

    #[test]
    fn rejects_missing_and_unknown_input() {
        for args in [
            vec!["rustwrap"],
            vec!["rustwrap", "exec"],
            vec!["rustwrap", "--sandbox"],
            vec!["rustwrap", "--sandbox", "bwrap"],
            vec!["rustwrap", "--unknown", "exec", "true"],
            vec!["rustwrap", "other", "true"],
            vec![
                "rustwrap",
                "--sandbox",
                "bwrap",
                "--sandbox",
                "bwrap",
                "exec",
                "true",
            ],
            vec!["rustwrap", "--sandbox=", "exec", "true"],
        ] {
            assert!(
                parse_strs(&args).is_err(),
                "arguments should be rejected: {args:?}"
            );
        }
    }
}
