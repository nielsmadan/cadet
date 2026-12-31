use cadet_sources::AdapterRegistry;
use cadet_sources::todoist::check;
use std::process::ExitCode;

const TOKEN: &str = "CADET_TODOIST_TEST_TOKEN";

fn main() -> ExitCode {
    if std::env::var(TOKEN).map_or(true, |token| token.trim().is_empty()) {
        eprintln!(
            "{TOKEN} is not set — this check reads a real Todoist account and needs a token for it"
        );
        return ExitCode::from(2);
    }
    let now_ms = jiff::Timestamp::now().as_millisecond();
    let home = std::env::temp_dir().join(format!(
        "cadet-todoist-check-{}-{now_ms}",
        std::process::id()
    ));
    let mut private = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut private, 0o700);
    if let Err(error) = private.create(&home) {
        eprintln!("could not create {}: {error}", home.display());
        return ExitCode::FAILURE;
    }
    let result = check::run(&home, TOKEN, &AdapterRegistry::default(), now_ms);
    let removed = std::fs::remove_dir_all(&home);
    if let Err(error) = removed {
        eprintln!(
            "could not remove {}, which holds a copy of the tasks: {error}",
            home.display()
        );
    }
    match result {
        Ok(report) => {
            println!("projects            {}", report.projects);
            println!("active tasks        {}", report.active);
            println!("sub-tasks           {}", report.sub_tasks);
            println!("recurring tasks     {}", report.recurring);
            println!("unknown checkpoint  {}", report.unknown_checkpoint);
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
