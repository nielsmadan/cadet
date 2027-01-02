use cadet_sources::todoist::live_write::{self, RunOptions};
use std::process::ExitCode;

const TOKEN: &str = "CADET_TODOIST_TEST_TOKEN";

fn main() -> ExitCode {
    let outcome = live_write::run_cli(
        std::env::args_os().skip(1),
        TOKEN,
        RunOptions::live_default(),
    );
    print!("{}", outcome.stdout);
    eprint!("{}", outcome.stderr);
    ExitCode::from(outcome.code)
}
