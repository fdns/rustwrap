use std::process::ExitCode;

fn main() -> ExitCode {
    match rustwrap::run(std::env::args_os()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("rustwrap: {error}");
            if error.is_usage() {
                eprintln!("Try 'rustwrap --help' for usage information.");
            }
            ExitCode::from(error.exit_code())
        }
    }
}
