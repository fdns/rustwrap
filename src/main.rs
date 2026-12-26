use std::process::ExitCode;

fn main() -> ExitCode {
    match rustwrap::run(std::env::args_os()) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("rustwrap: {error}");
            if error.is_usage() {
                eprintln!("Try 'rustwrap --help' for usage information.");
            } else if error.suggests_doctor() {
                eprintln!("Run 'rustwrap doctor' for a read-only readiness report.");
            }
            ExitCode::from(error.exit_code())
        }
    }
}
