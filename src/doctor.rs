use crate::agent;
use crate::host;
use crate::sandbox::SandboxBackend;
use crate::session::{HostEnvironment, SessionContext};
use std::fmt::Write as _;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Info,
    Ok,
    Warn,
    Fail,
}

impl Level {
    fn label(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiagnosticLine {
    level: Level,
    text: String,
}

impl DiagnosticLine {
    fn new(level: Level, text: impl Into<String>) -> Self {
        Self {
            level,
            text: text.into(),
        }
    }

    fn info(text: impl Into<String>) -> Self {
        Self::new(Level::Info, text)
    }

    fn ok(text: impl Into<String>) -> Self {
        Self::new(Level::Ok, text)
    }

    fn warn(text: impl Into<String>) -> Self {
        Self::new(Level::Warn, text)
    }

    fn fail(text: impl Into<String>) -> Self {
        Self::new(Level::Fail, text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiagnosticSection {
    title: String,
    lines: Vec<DiagnosticLine>,
}

/// A read-only readiness report produced by `rw doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DoctorReport {
    sections: Vec<DiagnosticSection>,
}

impl DoctorReport {
    fn push(&mut self, title: impl Into<String>, lines: Vec<DiagnosticLine>) {
        self.sections.push(DiagnosticSection {
            title: title.into(),
            lines,
        });
    }

    /// Only failed required checks change the exit status. Optional gaps and
    /// informational lines never make doctor fail.
    pub fn exit_code(&self) -> u8 {
        if self
            .sections
            .iter()
            .flat_map(|section| &section.lines)
            .any(|line| line.level == Level::Fail)
        {
            1
        } else {
            0
        }
    }

    pub fn render(&self) -> String {
        let mut output = String::new();
        output.push_str("rw doctor\n\n");
        output.push_str(
            "Read-only inspection: no DSH session is started, no browser is opened, and no \
             rustwrap or DSH state is written.\n",
        );
        output.push_str(
            "Required checks: sandbox backend, workspace, DSH/Node runtime, and DSH private-state \
             safety.\n",
        );
        output.push_str(
            "Optional: Rust and graphics. Uninitialized DSH state and optional gaps are reported \
             but do not change the exit status.\n",
        );
        output.push_str(
            "Exit status: 0 = required checks passed; 1 = required checks failed; 2 = usage \
             error.\n\n",
        );

        for section in &self.sections {
            output.push_str(&section.title);
            output.push('\n');
            for line in &section.lines {
                let text = one_line(&line.text);
                writeln!(output, "  [{}] {text}", line.level.label())
                    .expect("writing to a String cannot fail");
            }
            output.push('\n');
        }

        let failed = self
            .sections
            .iter()
            .flat_map(|section| &section.lines)
            .filter(|line| line.level == Level::Fail)
            .count();
        if failed == 0 {
            output.push_str("Result: required checks passed.\n");
        } else {
            output.push_str("Result: required checks failed.\n");
        }
        output
    }
}

fn one_line(text: &str) -> String {
    text.replace(['\n', '\r', '\t'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Gather a read-only readiness report for the selected backend and current
/// directory. This function performs probes and host discovery only; it never
/// starts DSH, opens a browser, seeds state, or locks state.
pub fn diagnose(
    backend: &dyn SandboxBackend,
    host: &HostEnvironment,
    cwd: &Path,
    euid: u32,
) -> DoctorReport {
    let mut report = DoctorReport::default();

    let mut backend_lines = Vec::new();
    match std::fs::canonicalize(cwd) {
        Ok(workspace) => match backend.probe(&workspace) {
            Ok(probe) => backend_lines.push(DiagnosticLine::ok(probe.summary().to_owned())),
            Err(error) => backend_lines.push(DiagnosticLine::fail(error.to_string())),
        },
        Err(error) => backend_lines.push(DiagnosticLine::fail(format!(
            "cannot resolve the current directory '{}' for the backend probe: {error}",
            cwd.display()
        ))),
    }
    report.push(
        format!("Sandbox backend ({})", backend.name()),
        backend_lines,
    );

    let context = match SessionContext::prepare(cwd, host, euid) {
        Ok(context) => {
            report.push(
                "Workspace",
                vec![DiagnosticLine::ok(format!(
                    "Workspace: {}",
                    context.workspace().display()
                ))],
            );
            Some(context)
        }
        Err(error) => {
            report.push("Workspace", vec![DiagnosticLine::fail(error.to_string())]);
            None
        }
    };

    let Some(context) = context else {
        report.push(
            "DSH",
            vec![DiagnosticLine::fail(
                "DSH/Node readiness was not checked because the workspace check failed.",
            )],
        );
        for title in [
            "DSH private state",
            "Rust (optional)",
            "Graphics (optional)",
        ] {
            report.push(
                title,
                vec![DiagnosticLine::info(
                    "Not checked because the workspace check failed.",
                )],
            );
        }
        return report;
    };

    let mut dsh_lines = Vec::new();
    match host::dsh::resolve_runtime(host, &context) {
        Ok(runtime) => {
            let prefix = runtime.command_prefix();
            if let Some(node) = prefix.first() {
                dsh_lines.push(DiagnosticLine::ok(format!(
                    "Node: {}",
                    Path::new(node).display()
                )));
            }
            if let Some(dsh) = prefix.get(1) {
                let source = match runtime.source() {
                    host::dsh::DshRuntimeSource::Path => "",
                    host::dsh::DshRuntimeSource::NpxCache => " (from npm npx cache)",
                };
                dsh_lines.push(DiagnosticLine::ok(format!(
                    "DSH entrypoint: {}{source}",
                    Path::new(dsh).display()
                )));
            }
            dsh_lines.push(DiagnosticLine::ok(
                "Node/DSH compatibility: accepted; declared engines.node constraints are checked \
                 when supported.",
            ));
        }
        Err(error) => dsh_lines.push(DiagnosticLine::fail(error.to_string())),
    }
    report.push("DSH", dsh_lines);

    let mut state_lines = Vec::new();
    let sandbox_dsh_home = agent::dsh::private_home(&context);
    match host::state::inspect_dsh_state(host, &context, &sandbox_dsh_home) {
        Ok(state) => {
            if state.initialized() {
                state_lines.push(DiagnosticLine::ok(format!(
                    "State directory: {} (initialized)",
                    state.location().display()
                )));
                if state.seed_current() {
                    state_lines.push(DiagnosticLine::ok("Seed marker: current."));
                } else {
                    state_lines.push(DiagnosticLine::warn(
                        "Seed marker: missing or stale; the next launch will seed missing \
                         allowlisted host files.",
                    ));
                }
                if state.private_dsh_home_exists() {
                    state_lines.push(DiagnosticLine::info(format!(
                        "Private DSH home: {} (present)",
                        state.private_dsh_home().display()
                    )));
                } else {
                    state_lines.push(DiagnosticLine::warn(format!(
                        "Private DSH home: {} (absent; the next launch will create it)",
                        state.private_dsh_home().display()
                    )));
                }
            } else {
                state_lines.push(DiagnosticLine::info(format!(
                    "State directory: {} (not initialized; the first DSH launch will create it)",
                    state.location().display()
                )));
            }
            if state.host_dsh_home_exists() {
                state_lines.push(DiagnosticLine::info(format!(
                    "Host DSH home (seed source): {} (present)",
                    state.host_dsh_home().display()
                )));
            } else {
                state_lines.push(DiagnosticLine::info(format!(
                    "Host DSH home (seed source): {} (not found)",
                    state.host_dsh_home().display()
                )));
            }
            state_lines.push(DiagnosticLine::info(
                "Seeding copies host DSH profile patches and credentials; resetting re-seeds them.",
            ));
        }
        Err(error) => state_lines.push(DiagnosticLine::fail(error.to_string())),
    }
    report.push("DSH private state", state_lines);

    let rust = host::rust::provision(host, &context);
    let mut rust_lines = Vec::new();
    if rust.available() {
        rust_lines.push(DiagnosticLine::ok("Rust runtime available (optional)."));
        if let Some(cargo_home) = rust.environment().get("CARGO_HOME") {
            rust_lines.push(DiagnosticLine::info(format!(
                "Cargo home (shared read-write): {}",
                Path::new(cargo_home).display()
            )));
        }
        if let Some(rustup_home) = rust.environment().get("RUSTUP_HOME") {
            rust_lines.push(DiagnosticLine::info(format!(
                "Rustup home and toolchains (read-only): {}",
                Path::new(rustup_home).display()
            )));
        }
    } else {
        rust_lines.push(DiagnosticLine::warn(
            "Rust runtime unavailable (optional); DSH and exec still launch without Rust tools.",
        ));
    }
    for warning in rust.warnings() {
        rust_lines.push(DiagnosticLine::warn(warning.clone()));
    }
    report.push("Rust (optional)", rust_lines);

    let graphics = host::graphics::inspect(host, &context);
    let mut graphics_lines = Vec::new();
    if graphics.gpu_devices().is_empty() {
        graphics_lines.push(DiagnosticLine::info("GPU device nodes: none detected."));
    } else {
        graphics_lines.push(DiagnosticLine::info(format!(
            "GPU device nodes: {}",
            display_paths(graphics.gpu_devices())
        )));
    }
    match (
        graphics.x11_display(),
        graphics.x11_socket(),
        graphics.x11_authority(),
    ) {
        (Some(display), Some(socket), authority) => {
            let authority = authority
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "none".to_owned());
            graphics_lines.push(DiagnosticLine::info(format!(
                "X11: DISPLAY={}, socket={}, authority={} (shares host IPC)",
                display.to_string_lossy(),
                socket.display(),
                authority
            )));
        }
        _ => graphics_lines.push(DiagnosticLine::info("X11: no usable local display.")),
    }
    match (graphics.wayland_display(), graphics.wayland_socket()) {
        (Some(display), Some(socket)) => {
            graphics_lines.push(DiagnosticLine::info(format!(
                "Wayland: WAYLAND_DISPLAY={}, socket={}",
                display.to_string_lossy(),
                socket.display()
            )));
        }
        _ => graphics_lines.push(DiagnosticLine::info("Wayland: no usable local display.")),
    }
    for warning in graphics.warnings() {
        graphics_lines.push(DiagnosticLine::warn(warning.clone()));
    }
    if graphics.usable() {
        graphics_lines.push(DiagnosticLine::ok(
            "--graphics can expose the detected graphics resources.",
        ));
    } else {
        graphics_lines.push(DiagnosticLine::warn(
            "--graphics would fail: no usable GPU or display resource was found.",
        ));
    }
    report.push("Graphics (optional)", graphics_lines);

    report
}

fn display_paths(paths: &[std::path::PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report_with(lines: &[(Level, &str)]) -> DoctorReport {
        let mut report = DoctorReport::default();
        report.push(
            "Example",
            lines
                .iter()
                .map(|(level, text)| DiagnosticLine::new(*level, *text))
                .collect(),
        );
        report
    }

    #[test]
    fn warnings_and_info_do_not_fail_the_report() {
        let report = report_with(&[
            (Level::Ok, "backend ready"),
            (Level::Warn, "Rust unavailable (optional)"),
            (Level::Info, "state not initialized"),
        ]);

        assert_eq!(report.exit_code(), 0);
        let rendered = report.render();
        assert!(rendered.contains("Result: required checks passed."));
        assert!(rendered.contains("[warn] Rust unavailable (optional)"));
        assert!(rendered.contains("[info] state not initialized"));
        assert!(!rendered.contains("failed."));
    }

    #[test]
    fn any_failure_marks_the_required_report_as_failed() {
        let report = report_with(&[
            (Level::Ok, "backend ready"),
            (Level::Fail, "DSH is unavailable"),
        ]);

        assert_eq!(report.exit_code(), 1);
        let rendered = report.render();
        assert!(rendered.contains("Result: required checks failed."));
        assert!(rendered.contains("[fail] DSH is unavailable"));
    }

    #[test]
    fn multiline_error_details_are_rendered_on_one_line() {
        let report = report_with(&[(Level::Fail, "first line\nsecond\tline")]);
        let rendered = report.render();

        assert!(rendered.contains("[fail] first line second line"));
        assert!(!rendered.contains("second\tline"));
    }

    #[test]
    fn report_explains_its_read_only_exit_policy() {
        let rendered = DoctorReport::default().render();

        assert!(rendered.contains("no DSH session is started"));
        assert!(rendered.contains("0 = required checks passed; 1 = required checks failed"));
        assert!(rendered.contains("Required checks: sandbox backend, workspace, DSH/Node"));
        assert!(rendered.contains("Optional: Rust and graphics"));
    }
}
