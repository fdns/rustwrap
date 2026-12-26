use crate::session::{FORWARDED_DSH_ENV, HostEnvironment, SessionContext};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

const DEFAULT_PROFILE: &str = "web";
const DSH_HOME_DIR: &str = ".dsh";
/// DSH's own filesystem sandbox would hide graphics and make shared host paths
/// read-only. The outer Bubblewrap sandbox is the security boundary instead.
pub const DSH_PERMISSION_MODE: &str = "danger-full-access";

/// Backend-neutral DSH launch plan.
///
/// The plan contains only DSH semantics: its arguments, DSH-specific
/// environment, and the path of its private home inside the sandbox. Host
/// Node/DSH discovery and mounts are added by host provisioning.
pub struct DshPlan {
    args: Vec<OsString>,
    environment: BTreeMap<String, OsString>,
    state_home: PathBuf,
}

impl DshPlan {
    pub fn args(&self) -> &[OsString] {
        &self.args
    }

    pub fn environment(&self) -> &BTreeMap<String, OsString> {
        &self.environment
    }

    pub fn state_home(&self) -> &PathBuf {
        &self.state_home
    }

    pub fn into_parts(self) -> (Vec<OsString>, BTreeMap<String, OsString>, PathBuf) {
        (self.args, self.environment, self.state_home)
    }
}

/// Apply DSH wrapper policy without discovering any host runtime paths.
pub fn plan(args: &[OsString], context: &SessionContext, host: &HostEnvironment) -> DshPlan {
    let state_home = private_home(context);
    let mut environment: BTreeMap<String, OsString> = BTreeMap::new();
    for name in FORWARDED_DSH_ENV {
        if let Some(value) = host.dsh_env.get(*name) {
            environment.insert((*name).to_owned(), value.clone());
        }
    }
    environment.insert("DSH_HOME".to_owned(), state_home.as_os_str().to_os_string());
    environment.insert(
        "DSH_PERMISSION_MODE".to_owned(),
        OsString::from(DSH_PERMISSION_MODE),
    );
    DshPlan {
        args: shape_args(args),
        environment,
        state_home,
    }
}

/// The private DSH home path inside the sandbox.
pub fn private_home(context: &SessionContext) -> PathBuf {
    context.home().join(DSH_HOME_DIR)
}

fn shape_args(args: &[OsString]) -> Vec<OsString> {
    let mut shaped = if args.is_empty() {
        vec![OsString::from("--profile"), OsString::from(DEFAULT_PROFILE)]
    } else {
        args.to_vec()
    };

    if uses_web_profile(args) {
        if !has_port_argument(&shaped) {
            shaped.push(OsString::from("--port"));
            shaped.push(OsString::from("0"));
        }
        if !shaped.iter().any(|argument| argument == "--no-open") {
            shaped.push(OsString::from("--no-open"));
        }
    }
    shaped
}

/// Detect the built-in Web profile while respecting the launcher's option
/// segment. Everything after the profile belongs to that profile's app.
fn uses_web_profile(args: &[OsString]) -> bool {
    if args.is_empty() {
        return true;
    }

    let mut index = 0;
    while index < args.len() {
        let Some(argument) = args[index].to_str() else {
            return false;
        };
        match argument {
            "--profile" => {
                return args.get(index + 1).and_then(|value| value.to_str()) == Some("web");
            }
            "--from-default-profile" | "--patch" => {
                index += 2;
            }
            "--dump-config" | "--dump-config-schema" | "--dump-default-config" => {
                index += 1;
            }
            "--help" | "-h" | "--version" | "-V" => return false,
            _ if argument.starts_with("--profile=") => {
                return argument.strip_prefix("--profile=") == Some("web");
            }
            _ if argument.starts_with('-') => return false,
            _ => return argument == "web",
        }
    }
    false
}

fn has_port_argument(args: &[OsString]) -> bool {
    args.iter().any(|argument| {
        argument == "--port"
            || argument
                .to_str()
                .is_some_and(|argument| argument.starts_with("--port="))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestDir, host_environment};
    use std::ffi::OsString;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    fn text(values: &[OsString]) -> Vec<String> {
        values
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn empty_invocation_selects_web_with_safe_defaults() {
        assert_eq!(
            text(&shape_args(&[])),
            ["--profile", "web", "--port", "0", "--no-open"]
        );
    }

    #[test]
    fn web_profile_gets_defaults_without_duplicating_arguments() {
        assert_eq!(
            text(&shape_args(&args(&["web"]))),
            ["web", "--port", "0", "--no-open"]
        );
        assert_eq!(
            text(&shape_args(&args(&["web", "--port", "8080"]))),
            ["web", "--port", "8080", "--no-open"]
        );
        assert_eq!(
            text(&shape_args(&args(&["web", "--port=8080", "--no-open"]))),
            ["web", "--port=8080", "--no-open"]
        );
        assert_eq!(
            text(&shape_args(&args(&["--profile", "web"]))),
            ["--profile", "web", "--port", "0", "--no-open"]
        );
        assert_eq!(
            text(&shape_args(&args(&[
                "--patch",
                "extra.yml",
                "--profile",
                "web",
            ]))),
            [
                "--patch",
                "extra.yml",
                "--profile",
                "web",
                "--port",
                "0",
                "--no-open",
            ]
        );
    }

    #[test]
    fn other_invocations_pass_through_unchanged() {
        for invocation in [
            vec!["headless", "run the tests"],
            vec!["--profile", "headless", "--help"],
            vec!["plugin", "add", "some-plugin"],
            vec!["--version"],
            vec!["--help"],
            vec!["--profile", "acp"],
        ] {
            assert_eq!(
                text(&shape_args(&args(&invocation))),
                invocation,
                "unexpected rewrite of {invocation:?}"
            );
        }
    }

    #[test]
    fn plan_sets_private_home_and_outer_boundary_policy() {
        let directory = TestDir::new("dsh-agent");
        let home = directory.dir("home");
        let workspace = directory.dir("workspace");
        let mut host = host_environment(&home);
        host.dsh_env
            .insert("DEEPSEEK_API_KEY".to_owned(), OsString::from("test-secret"));
        host.dsh_env.insert(
            "HTTPS_PROXY".to_owned(),
            OsString::from("http://proxy.invalid:8080"),
        );
        host.dsh_env.insert(
            "UNRELATED_TOKEN".to_owned(),
            OsString::from("must-not-be-added-by-agent"),
        );
        let context =
            SessionContext::prepare(&workspace, &host, 1000).expect("context should be built");
        let plan = plan(&[], &context, &host);

        let home = std::fs::canonicalize(home).unwrap();
        assert_eq!(plan.state_home(), &home.join(".dsh"));
        assert_eq!(
            plan.environment().get("DSH_HOME").unwrap(),
            home.join(".dsh").as_os_str()
        );
        assert_eq!(
            plan.environment().get("DSH_PERMISSION_MODE").unwrap(),
            DSH_PERMISSION_MODE
        );
        assert_eq!(
            plan.environment().get("DEEPSEEK_API_KEY").unwrap(),
            "test-secret"
        );
        assert_eq!(
            plan.environment().get("HTTPS_PROXY").unwrap(),
            "http://proxy.invalid:8080"
        );
        assert!(!plan.environment().contains_key("UNRELATED_TOKEN"));
        assert!(!plan.environment().contains_key("DSH_AGENTS_HOME"));
    }
}
