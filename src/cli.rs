use crate::error::Error;
use std::ffi::OsString;

pub const DEFAULT_SANDBOX: &str = "bwrap";

pub const HELP: &str = "\
rustwrap - run a command in a sandbox

USAGE:
    rustwrap [--sandbox bwrap] exec [--] COMMAND [ARGS...]

OPTIONS:
    --sandbox <NAME>   Sandbox backend to use (default: bwrap)
    -h, --help         Print this help
    -V, --version      Print the version

The current directory is the sandbox workspace and must be a project directory,
not a system directory or the home directory itself. Wrapper options must
precede the subcommand; arguments after 'exec' are passed to the command
unchanged.
";

/// A validated command-line invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    Run(RunCommand),
    Help,
    Version,
}

/// The arguments for one command launch inside the selected backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCommand {
    pub sandbox: String,
    pub command: Vec<OsString>,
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
                command,
            }));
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
        "missing command; expected 'rustwrap [--sandbox bwrap] exec [--] COMMAND [ARGS...]'",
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
    fn defaults_to_bubblewrap() {
        let command = run(&["rustwrap", "exec", "printf", "%s", "hello"]);
        assert_eq!(command.sandbox, "bwrap");
        assert_eq!(
            command.command,
            ["printf", "%s", "hello"].map(OsString::from)
        );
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
        assert_eq!(command.command, ["sh", "-c", "true"].map(OsString::from));

        let command = run(&["rustwrap", "--sandbox=bwrap", "exec", "true"]);
        assert_eq!(command.sandbox, "bwrap");
        assert_eq!(command.command, ["true"].map(OsString::from));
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
            command.command,
            ["--sandbox", "not-a-wrapper-option", "--help"].map(OsString::from)
        );
    }

    #[test]
    fn a_separator_can_only_be_consumed_once() {
        let command = run(&["rustwrap", "exec", "--", "--", "value"]);
        assert_eq!(command.command, ["--", "value"].map(OsString::from));
    }

    #[test]
    fn help_and_version_are_supported() {
        assert_eq!(parse_strs(&["rustwrap", "--help"]).unwrap(), Parsed::Help);
        assert_eq!(parse_strs(&["rustwrap", "-h"]).unwrap(), Parsed::Help);
        assert_eq!(
            parse_strs(&["rustwrap", "--version"]).unwrap(),
            Parsed::Version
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
