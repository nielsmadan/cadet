#![deny(clippy::print_stdout, clippy::print_stderr)]

mod add;
mod dirmatch;
mod json;
mod lookup;
mod output;
mod project;
mod prompt;
mod source;
mod transfer;
mod tree;

use cadet_app::{
    App, AppError, BodyEdit, Draft, ReconcileReport, RejectReason, TaskChanges, TaskHierarchy,
    check_title, parse_priority_for, parse_tag, render_field_value,
};
use cadet_core::{
    Backend, BackendError, Capability, Dependency, DependencyLink, DueBucket, FieldType,
    FieldValue, ParentLink, Priority, ProjectConfig, Revision, SubTaskCounts, Task, TaskFilter,
    TaskKey, TaskUid, revision,
};
use cadet_registry::{BackendKind, Project, Registry};
use cadet_sources::{AdapterRegistry, KnownSource, ProjectNames, SourceBackend, SourceError};
use cadet_store_sqlite::TaskSummary;
use clap::{Parser, Subcommand};
use lookup::{Titles, check_not_blank, parse_key, parse_key_cached, resolve_keys};
use std::collections::BTreeMap;

#[derive(Parser)]
#[command(name = "cadet", version = env!("CADET_VERSION"), about = "Tasks that live in your files")]
struct Cli {
    /// Select a project (overrides CADET_PROJECT, folder match, default, and key-based lookup)
    #[arg(long, global = true)]
    project: Option<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum DueArg {
    Today,
    Week,
    Overdue,
}

impl From<DueArg> for DueBucket {
    fn from(d: DueArg) -> Self {
        match d {
            DueArg::Today => DueBucket::Today,
            DueArg::Week => DueBucket::Week,
            DueArg::Overdue => DueBucket::Overdue,
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Atomically take an unowned task and move it to another state
    Claim(OwnershipArgs),
    /// Atomically release an owned task and move it to another state
    Release(OwnershipArgs),
    /// Manage projects
    Project {
        /// Declared only to keep clap's global `--project` out of this
        /// subtree: a global arg is propagated to every subcommand that does
        /// not already define one by that name, and `cadet project add
        /// --help` listing a flag for selecting the project to act on is
        /// nonsense in a command group that creates and lists them. Noted on
        /// stderr rather than ignored if it is actually passed, and never
        /// fatal: clap fills this field from the root spelling too, so
        /// refusing it would break `cadet --project work project ls`.
        #[arg(long, hide = true)]
        project: Option<String>,
        #[command(subcommand)]
        cmd: Option<project::ProjectCmd>,
    },
    /// Manage other machines and rename their projects on this client
    Source {
        #[arg(long, hide = true)]
        project: Option<String>,
        #[command(subcommand)]
        cmd: Option<source::SourceCmd>,
    },
    /// Add a task
    Add {
        /// Task title. Quote shorthand such as `"[bug] fix it | what it does"`:
        /// `[tag]` adds tags, `\[text]` keeps brackets literal, and the first
        /// ` | ` starts the description.
        title: Vec<String>,
        /// Treat title and description literally, disabling all shorthand
        #[arg(long)]
        literal: bool,
        /// Walk through task creation in a terminal
        #[arg(long)]
        interactive: bool,
        /// Due date: 2026-08-10, `today`, `tomorrow`, `10d`, `+10d`, `1w`, or `aug10`
        #[arg(long)]
        due: Option<String>,
        /// Create the task with no due date, ignoring any configured default
        #[arg(long, conflicts_with = "due")]
        no_due: bool,
        /// Tag to attach, repeatable
        #[arg(long = "tag", value_parser = parse_tag)]
        tags: Vec<String>,
        /// Priority, defaults to the project's default priority (by default: high, normal, low)
        #[arg(long)]
        priority: Option<String>,
        /// Initial state, defaults to the workflow's initial state
        #[arg(long)]
        state: Option<String>,
        /// Parent task key (e.g. EPIC-1 or project/EPIC-1)
        #[arg(long)]
        parent: Option<String>,
        /// name=value, repeatable. Only declared fields (or the reserved
        /// names handled by their own flags) are accepted.
        #[arg(long = "set")]
        set: Vec<String>,
        /// Read the description from a file, or `-` for standard input.
        /// The text is taken as it is, without shorthand.
        #[arg(
            long = "body-file",
            value_name = "PATH",
            conflicts_with = "interactive"
        )]
        body_file: Option<String>,
    },
    /// Set fields on a task
    Set {
        /// Task key (e.g. DEMO-1 or project/DEMO-1), its number, or the start of the title
        key: String,
        /// name=value, repeatable. An empty value clears the field.
        assignments: Vec<String>,
    },
    /// Manage task prerequisites
    Depends {
        #[command(subcommand)]
        cmd: DependsCmd,
    },
    /// Set or remove a task's parent
    Parent {
        #[command(subcommand)]
        cmd: ParentCmd,
    },
    /// Show tasks as a hierarchy tree
    Tree {
        /// Optional root task key (e.g. EPIC-1 or project/EPIC-1); shows full tree when omitted
        key: Option<String>,
        /// Include completed root tasks and completed sub-trees
        #[arg(long)]
        all: bool,
        /// Show the hierarchy across every configured project
        #[arg(long, conflicts_with = "project", conflicts_with = "key")]
        all_projects: bool,
        /// Emit stable machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// List tasks
    Ls {
        /// List tasks from every configured project
        #[arg(long, conflicts_with = "project")]
        all_projects: bool,
        /// Include terminal states (e.g. done)
        #[arg(long)]
        all: bool,
        /// Only tasks in this state, repeatable (OR'd)
        #[arg(long = "state")]
        states: Vec<String>,
        /// Only tasks with this tag, repeatable (AND'd)
        #[arg(long = "tag", value_parser = parse_tag)]
        tags: Vec<String>,
        /// Only tasks at this priority (by default: high, normal, low)
        #[arg(long)]
        priority: Option<String>,
        /// Only tasks due today, in the next week, or already overdue
        #[arg(long, value_enum, ignore_case = true)]
        due: Option<DueArg>,
        /// Only tasks due before this date
        #[arg(long)]
        due_before: Option<String>,
        /// Only tasks due after this date
        #[arg(long)]
        due_after: Option<String>,
        /// name=value against a declared field, repeatable (AND'd)
        #[arg(long = "field")]
        fields: Vec<String>,
        /// Only tasks with a safely absent owner
        #[arg(long)]
        unowned: bool,
        /// Only tasks whose prerequisites are satisfied
        #[arg(long)]
        eligible: bool,
        /// Emit stable machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Show one task
    Show {
        #[arg(
            long_help = "Task key, number or start of the title. For a renamed source project use its prefix on this client. With source/project/key or --project source/project either prefix works."
        )]
        /// Task key (e.g. DEMO-1 or project/DEMO-1), its number, or the start of the title
        key: String,
        /// Emit JSON with the task revision, the client's key and, for a changed key, server_key
        #[arg(long)]
        json: bool,
    },
    /// Edit a copy of a task's file in $EDITOR and save it when the editor exits,
    /// or change its description from a file
    ///
    /// With `$EDITOR`, changes others make to the task meanwhile are kept. If they touch the same
    /// field or lines as your edit, nothing is saved and the error names the file that holds your
    /// text. An unconditional `--body-file` can overwrite someone else's description changes, so
    /// use `--append-body-file` to add a note or pair `--body-file` with `--if-revision` and the
    /// revision from `show --json` to guard the replacement.
    /// Changes elsewhere in the task, such as a new state, also make the revision stale.
    Edit {
        /// Task key (e.g. DEMO-1 or project/DEMO-1), its number, or the start of the title
        key: String,
        /// Replace the description from a file, or `-` for standard input.
        /// The text is taken as it is, without shorthand.
        #[arg(long = "body-file", value_name = "PATH")]
        body_file: Option<String>,
        /// Append a note from a file, or `-` for standard input
        #[arg(long, value_name = "PATH", conflicts_with = "body_file")]
        append_body_file: Option<String>,
        /// Replace only if the task still matches this revision from `show --json`
        #[arg(
            long,
            value_name = "REVISION",
            requires = "body_file",
            conflicts_with = "append_body_file"
        )]
        if_revision: Option<String>,
    },
    /// Mark one or more tasks done using the workflow's terminal state
    Done {
        /// Task keys (e.g. DEMO-1 or project/DEMO-1), their numbers, or the starts of titles
        #[arg(required = true)]
        keys: Vec<String>,
        /// Close even if the task still has open sub-tasks
        #[arg(long)]
        force: bool,
        /// Emit the completed and newly unblocked tasks as JSON
        #[arg(long)]
        json: bool,
    },
    /// Move a task to a state (to move tasks to another project, use `cadet transfer`)
    Mv {
        /// Task key (e.g. DEMO-1 or project/DEMO-1), its number, or the start of the title
        key: String,
        /// Target workflow state
        state: String,
        /// Move to a terminal state even if the task still has open sub-tasks
        #[arg(long)]
        force: bool,
        /// Emit the moved and newly unblocked tasks as JSON
        #[arg(long)]
        json: bool,
    },
    /// Transfer one or more tasks to another project (to change a task's state within a project, use `cadet mv`)
    Transfer {
        /// Task keys (e.g. DEMO-1 or project/DEMO-1) or their numbers. Titles are refused
        #[arg(required = true)]
        keys: Vec<String>,
        /// Target project (e.g. `cadet` or `studio/cadet`)
        #[arg(long, required_unless_present = "cancel", conflicts_with = "cancel")]
        to: Option<String>,
        /// Preview what would move and what does not fit without changing anything
        #[arg(long, conflicts_with = "cancel")]
        dry_run: bool,
        /// State to use in the target project for tasks whose state does not fit there
        #[arg(long, conflicts_with = "cancel")]
        state: Option<String>,
        /// Priority to use in the target project for tasks whose priority does not fit there
        #[arg(long, conflicts_with = "cancel")]
        priority: Option<String>,
        /// Drop custom fields whose name, type, or value does not fit the target project
        #[arg(long, conflicts_with = "cancel")]
        drop_fields: bool,
        /// Include all sub-tasks in the same source project at every depth (including through other projects)
        #[arg(long)]
        with_sub_tasks: bool,
        /// Cancel an unfinished transfer and restore the source task if the target copy is unchanged
        #[arg(long)]
        cancel: bool,
        /// With `--cancel`, close the transfer and keep the source without touching the target
        #[arg(long, requires = "cancel")]
        leave_copy: bool,
        /// Emit stable machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove one or more tasks
    Rm {
        /// Task keys (e.g. DEMO-1 or project/DEMO-1) or their numbers. Titles are refused
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// Adopt every pending hand-written note immediately
    Adopt,
    /// Report project health, pending counts, stranded states, and unreadable files
    Doctor {
        #[command(subcommand)]
        cmd: Option<DoctorCmd>,
    },
    /// Show the last change and take it back
    ///
    /// On a local Markdown project, this covers everyone who writes to the project, so the last
    /// change may not be yours. On a remote Markdown project on a configured server, you must be
    /// authenticated with an individual server identity and undo targets only your own most recent
    /// recorded change. At a terminal, undo asks before it acts. Without one it changes nothing,
    /// names the change's id and exits 1; `--op <id>` then takes back that change.
    ///
    /// Undo refuses if an affected task changed, moved or was removed since, if an unrecorded
    /// change intervened, or if a task would return to a state or priority the project no longer
    /// has. `--force` is only available for local Markdown projects and is refused remotely.
    Undo {
        /// Take back the change with this id without asking, if it is still the change to undo
        #[arg(long, value_name = "ID")]
        op: Option<String>,
        /// Go ahead where local undo would refuse: step over a change that was not recorded,
        /// replace newer edits (they stay in the safety net's history), restore a removed state.
        /// Not supported for remote projects.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum DependsCmd {
    /// Add a prerequisite by task key
    Add {
        /// Task key (e.g. DEMO-1 or project/DEMO-1), its number, or the start of the title
        key: String,
        /// Prerequisite key (e.g. OTHER-1 or project/OTHER-1) or its number in the task's project
        prerequisite: String,
    },
    /// Remove a prerequisite by key or the UID of an unavailable task
    Remove {
        /// Task key (e.g. DEMO-1 or project/DEMO-1), its number, or the start of the title
        key: String,
        /// Prerequisite key, its number in the task's project, or UID
        prerequisite: String,
    },
}

#[derive(Subcommand)]
enum ParentCmd {
    /// Set or change a task's parent
    Set {
        /// Task key (e.g. DEMO-1 or project/DEMO-1), its number, or the start of the title
        key: String,
        /// Parent key (e.g. EPIC-1 or project/EPIC-1)
        parent: String,
    },
    /// Remove a task's parent
    #[command(alias = "rm")]
    Remove {
        /// Task key (e.g. DEMO-1 or project/DEMO-1), its number, or the start of the title
        key: String,
    },
}

#[derive(clap::Args)]
struct OwnershipArgs {
    /// Task key (e.g. DEMO-1 or project/DEMO-1), its number, or the start of the title
    key: String,
    /// UID from the task notice
    #[arg(long)]
    uid: String,
    /// Owner taking or releasing the task
    #[arg(long)]
    owner: String,
    /// Required current state
    #[arg(long)]
    from: String,
    /// Destination state
    #[arg(long)]
    to: String,
    /// Emit the updated task as stable machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum DoctorCmd {
    /// Move every task stuck in an undeclared state into a declared one.
    ///
    /// The way back from a `[workflow]` edited by hand, pulled in from
    /// another machine, or otherwise changed out from under tasks that were
    /// already in the removed state — every ordinary write refuses those
    /// tasks, including the move that would fix them.
    RepairState {
        /// Undeclared state currently held by stranded tasks
        from: String,
        /// Declared workflow state to move them into
        to: String,
    },
    /// Confirm that missing task files were removed outside Cadet and drop them from the index.
    ///
    /// Lists every missing task by key, title, and path, asks for confirmation at a terminal
    /// (or requires `--count <N>` matching the missing count without a terminal), and removes
    /// only those tasks without lowering the high-water key number. `cadet undo` cannot take
    /// back this removal.
    AcceptMissing {
        /// Required without a terminal: must match the number of missing tasks
        #[arg(long)]
        count: Option<usize>,
        /// Emit the accepted missing tasks as JSON
        #[arg(long)]
        json: bool,
    },
}

pub(crate) const TEMPLATE: &str = r#"[project]
id = "{id}"
name = "{name}"
prefix = "{prefix}"

[workflow]
states = ["todo", "doing", "blocked", "done"]
initial = "todo"
terminal = ["done"]

# Custom fields — uncomment to declare your own, then set them with
# `cadet add --set estimate=3` or `cadet set <KEY> size=m`.
# [[fields]]
# name = "estimate"
# type = "int"
#
# [[fields]]
# name = "size"
# type = "enum"
# values = ["s", "m", "l"]
"#;

#[derive(Debug)]
struct SilentFailure;

impl std::fmt::Display for SilentFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("")
    }
}

impl std::error::Error for SilentFailure {}

thread_local! {
    static ACTIVE_ADAPTERS: std::cell::RefCell<Option<AdapterRegistry>> =
        const { std::cell::RefCell::new(None) };
    static SHOWN_NOTES: std::cell::RefCell<std::collections::BTreeSet<String>> =
        const { std::cell::RefCell::new(std::collections::BTreeSet::new()) };
    static SHOWN_WARNINGS: std::cell::RefCell<std::collections::BTreeSet<(String, String)>> =
        const { std::cell::RefCell::new(std::collections::BTreeSet::new()) };
}

pub fn default_adapters() -> AdapterRegistry {
    #[cfg(feature = "fixture-adapter")]
    {
        AdapterRegistry::with_fixture()
    }
    #[cfg(not(feature = "fixture-adapter"))]
    {
        AdapterRegistry::default()
    }
}

pub(crate) fn adapters() -> AdapterRegistry {
    // Shared by the whole process, so an adapter can reuse what it learned earlier in a command.
    static DEFAULT: std::sync::OnceLock<AdapterRegistry> = std::sync::OnceLock::new();
    ACTIVE_ADAPTERS
        .with(|cell| cell.borrow().clone())
        .unwrap_or_else(|| DEFAULT.get_or_init(default_adapters).clone())
}

pub struct CliRunResult {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

pub fn run_with_adapters<I, S>(
    args: I,
    home: std::path::PathBuf,
    adapters: AdapterRegistry,
) -> CliRunResult
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString> + Clone,
{
    let prev = ACTIVE_ADAPTERS.with(|cell| cell.replace(Some(adapters)));
    SHOWN_NOTES.with(|cell| cell.borrow_mut().clear());
    SHOWN_WARNINGS.with(|cell| cell.borrow_mut().clear());
    struct Reset(Option<AdapterRegistry>);
    impl Drop for Reset {
        fn drop(&mut self) {
            let prev = self.0.take();
            let _ = ACTIVE_ADAPTERS.try_with(|cell| cell.replace(prev));
            let _ = SHOWN_NOTES.try_with(|cell| cell.borrow_mut().clear());
            let _ = SHOWN_WARNINGS.try_with(|cell| cell.borrow_mut().clear());
        }
    }
    let _guard = Reset(prev);
    let (res, stdout, stderr) = output::with_capture(|| {
        let cli = match Cli::try_parse_from(args) {
            Ok(cli) => cli,
            Err(err) => {
                let text = err.to_string();
                let is_ok = err.exit_code() == 0;
                if is_ok {
                    let _ = output::write_stdout(&text);
                } else {
                    output::write_stderr_line(text.trim_end_matches('\n'));
                }
                return is_ok;
            }
        };
        let reg = match Registry::load_from(home) {
            Ok(reg) => reg,
            Err(err) => {
                output::write_stderr_line(&format!("error: {}", escaped(&err.to_string(), "\n\t")));
                return false;
            }
        };
        match run_parsed(cli, reg) {
            Ok(()) => true,
            Err(e) if e.is::<SilentFailure>() => false,
            Err(e) => {
                output::write_stderr_line(&format!("error: {}", escaped(&e.to_string(), "\n\t")));
                false
            }
        }
    });
    CliRunResult {
        ok: res,
        stdout,
        stderr,
    }
}

pub fn main_entry() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) if e.is::<SilentFailure>() => std::process::ExitCode::FAILURE,
        Err(e) => {
            output::write_stderr_line(&format!("error: {}", escaped(&e.to_string(), "\n\t")));
            std::process::ExitCode::FAILURE
        }
    }
}

pub(crate) fn print_notes(notes: &[String]) {
    let mut stderr = Vec::new();
    collect_notes(notes, &mut stderr);
    output::write_stderr_lines(&stderr);
}

pub(crate) fn collect_notes(notes: &[String], stderr: &mut Vec<String>) {
    for note in notes {
        collect_note(note, stderr);
    }
}

// A command may reach one server twice; each note is worth saying once.
pub(crate) fn print_note(note: &str) {
    let mut stderr = Vec::new();
    collect_note(note, &mut stderr);
    output::write_stderr_lines(&stderr);
}

pub(crate) fn collect_note(note: &str, stderr: &mut Vec<String>) {
    let inserted = SHOWN_NOTES.with(|cell| cell.borrow_mut().insert(note.to_string()));
    if inserted {
        stderr.push(terminal_safe(note));
    }
}

pub(crate) fn find_project(reg: &Registry, id: &str) -> Result<Option<Project>, String> {
    let adapters = adapters();
    cadet_sources::find_project_with_adapters(reg, id, jiff_now_ms(), &adapters, &print_note)
        .map_err(|err| err.to_string())
}

pub(crate) fn known_projects(reg: &Registry) -> String {
    let local = reg.projects.iter().map(|project| project.id.clone());
    let adapters = adapters();
    let remote = cadet_sources::known_sources_with_adapters(reg, &adapters)
        .unwrap_or_default()
        .into_iter()
        .flat_map(|source| source.projects)
        .map(|known| known.project.id);
    let ids: Vec<String> = local.chain(remote).collect();
    if ids.is_empty() {
        return "(none)".to_string();
    }
    ids.join(", ")
}

pub(crate) fn open_remote(
    reg: &Registry,
    p: &Project,
) -> Result<Box<dyn SourceBackend>, SourceError> {
    let adapters = adapters();
    let opened = cadet_sources::open_remote_with_adapters(reg, p, &adapters)?;
    print_notes(&opened.warnings);
    Ok(opened.backend)
}

// For a backend that is used on its own; `collect_warnings` reports those of an `App`.
pub(crate) fn print_remote_warnings(remote: &dyn Backend) {
    let mut stderr = Vec::new();
    collect_remote_warnings(remote, &mut stderr);
    output::write_stderr_lines(&stderr);
}

pub(crate) fn collect_remote_warnings(remote: &dyn Backend, stderr: &mut Vec<String>) {
    for warning in remote.drain_warnings() {
        collect_note(&format!("⚠ {warning}"), stderr);
    }
}

pub(crate) fn project_error(project: &Project, err: BackendError) -> Box<dyn std::error::Error> {
    match SourceError::from_project(project, &err) {
        Some(err) => err.into(),
        None => err.into(),
    }
}

fn reconcile_error(project: &Project, err: AppError) -> Box<dyn std::error::Error> {
    match err {
        AppError::Backend(err) => project_error(project, err),
        err => err.into(),
    }
}

fn explain(
    reg: &Registry,
    project: &Project,
    err: Box<dyn std::error::Error>,
) -> Box<dyn std::error::Error> {
    let backend = match err.downcast_ref::<AppError>() {
        Some(AppError::Backend(err)) => Some(err),
        _ => err.downcast_ref::<BackendError>(),
    };
    match (backend, project.source.as_deref()) {
        (
            Some(
                cause @ (BackendError::Unavailable(_)
                | BackendError::WriteUncertain(_)
                | BackendError::ProjectUnavailable(_)
                | BackendError::TokenRejected
                | BackendError::AccessLost(_)
                | BackendError::ProjectDeleted(_)
                | BackendError::RateLimited { .. }),
            ),
            Some(source),
        ) => SourceError::from_project(project, cause)
            .unwrap_or_else(|| SourceError::from_backend(source, cause))
            .into(),
        _ => match err.downcast::<AppError>() {
            Ok(error) => ProjectNames::new(reg, &project.id)
                .display_error(*error)
                .into(),
            Err(error) => error,
        },
    }
}

pub(crate) fn open_app_with_remote(
    reg: &Registry,
    p: &Project,
    lock: &std::fs::File,
    remote: Option<Box<dyn SourceBackend>>,
    stderr: &mut Vec<String>,
) -> Result<App, Box<dyn std::error::Error>> {
    let adapters = adapters();
    let opened = cadet_sources::open_project_with_adapters(reg, p, lock, remote, &adapters)?;
    collect_notes(&opened.warnings, stderr);
    Ok(opened.app)
}

pub(crate) fn lock_project(reg: &Registry, project: &Project) -> std::io::Result<std::fs::File> {
    reg.lock_tasks(project, |limit| announce_wait(&project.id, limit))
}

fn lock_project_until(
    reg: &Registry,
    project: &Project,
    deadline: std::time::Instant,
    announced: bool,
) -> std::io::Result<std::fs::File> {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    reg.lock_tasks_for(project, remaining, |limit| {
        if !announced {
            announce_wait(&project.id, limit);
        }
    })
}

type SharedReadResult<T> = Result<Option<(T, Vec<String>)>, Box<dyn std::error::Error>>;

fn try_markdown_read_shared<T>(
    reg: &Registry,
    project: &Project,
    deadline: std::time::Instant,
    announced: &mut bool,
    stderr: &mut Vec<String>,
    f: impl FnOnce(&App, &mut Vec<String>) -> Result<T, Box<dyn std::error::Error>>,
) -> SharedReadResult<T> {
    if project.backend != BackendKind::Markdown {
        return Ok(None);
    }
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let lock = reg.lock_tasks_shared_for(project, remaining, |limit| {
        if !*announced {
            *announced = true;
            announce_wait(&project.id, limit);
        }
    })?;
    let Ok(Some(app)) = cadet_sources::open_local_markdown_read_only_with_adapters(
        reg,
        project,
        &lock,
        &adapters(),
    ) else {
        return Ok(None);
    };
    match app.reconcile_read_only() {
        Ok(true) => {}
        Ok(false) | Err(_) => {
            drop(lock);
            drop(app);
            return Ok(None);
        }
    }
    let res = f(&app, stderr);
    let mut trailing = Vec::new();
    collect_warnings(&app, &mut trailing);
    drop(lock);
    drop(app);
    match res {
        Ok(value) => Ok(Some((value, trailing))),
        Err(err) => {
            stderr.extend(trailing);
            Err(err)
        }
    }
}

pub(crate) fn lock_project_id(reg: &Registry, id: &str) -> std::io::Result<std::fs::File> {
    cadet_registry::lock_project(&reg.root, id, |limit| announce_wait(id, limit))
}

pub(crate) fn announce_wait(id: &str, limit: std::time::Duration) {
    let secs = limit.as_secs() + u64::from(limit.subsec_nanos() > 0);
    output::write_stderr_line(&format!(
        "waiting up to {secs}s for the lock on project `{id}`"
    ));
}

fn is_cached_read_fallback(err: &AppError) -> bool {
    err.is_unavailable()
        || matches!(
            err,
            AppError::Backend(BackendError::AccessLost(_) | BackendError::ProjectDeleted(_))
        )
}

fn is_unavailable_err(err: &(dyn std::error::Error + 'static)) -> bool {
    err.downcast_ref::<AppError>()
        .is_some_and(is_cached_read_fallback)
        || err.downcast_ref::<BackendError>().is_some_and(|e| {
            matches!(
                e,
                BackendError::Unavailable(_)
                    | BackendError::ProjectUnavailable(_)
                    | BackendError::RateLimited { .. }
                    | BackendError::AccessLost(_)
                    | BackendError::ProjectDeleted(_)
            )
        })
}

pub(crate) fn local_time(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .map(|at| {
            at.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|_| "an unknown time".into())
}

const CACHED_READ_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

enum ReadAccess {
    Locked(std::fs::File, bool),
    Cached { app: Box<App> },
}

fn lock_for_read(
    reg: &Registry,
    project: &Project,
    allow_offline: bool,
) -> Result<ReadAccess, Box<dyn std::error::Error>> {
    if allow_offline
        && let Some(app) = cadet_sources::open_cached_with_adapters(reg, project, &adapters())?
        && app.load_cached_project().is_ok()
    {
        match reg.lock_tasks_for(project, CACHED_READ_LOCK_WAIT, |_| {}) {
            Ok(lock) => return Ok(ReadAccess::Locked(lock, true)),
            Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
                return Ok(ReadAccess::Cached { app: Box::new(app) });
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(ReadAccess::Locked(lock_project(reg, project)?, false))
}

fn open_app_for_read(
    reg: &Registry,
    project: &Project,
    lock: &std::fs::File,
    has_cache: bool,
    prepared_remote: Option<Box<dyn SourceBackend>>,
    stderr: &mut Vec<String>,
) -> Result<App, Box<dyn std::error::Error>> {
    let remote = match (
        prepared_remote,
        project.backend == BackendKind::Remote && has_cache,
    ) {
        (Some(remote), true) => Some(remote.with_cached_read_timeout()),
        (Some(remote), false) => Some(remote),
        (None, true) => {
            let adapters = adapters();
            match cadet_sources::open_remote_with_adapters(reg, project, &adapters) {
                Ok(opened) => {
                    collect_notes(&opened.warnings, stderr);
                    Some(opened.backend.with_cached_read_timeout())
                }
                Err(
                    err @ (SourceError::Unreachable(_)
                    | SourceError::ProjectUnavailable(_)
                    | SourceError::RateLimited { .. }
                    | SourceError::AccessLost(_)
                    | SourceError::ProjectDeleted(_)),
                ) => {
                    if let Some(app) =
                        cadet_sources::open_cached_with_source_error(reg, project, err.clone())?
                    {
                        return Ok(app);
                    }
                    return Err(err.into());
                }
                Err(err) => return Err(err.into()),
            }
        }
        (None, false) => None,
    };
    open_app_with_remote(reg, project, lock, remote, stderr)
}

fn rfc3339_ms(ms: i64) -> Option<String> {
    jiff::Timestamp::from_millisecond(ms)
        .ok()
        .map(|at| at.to_string())
}

fn format_as_of(ms: Option<i64>) -> String {
    match ms {
        Some(ms) => format!("as of {}", local_time(ms)),
        None => "from an earlier sync".into(),
    }
}

#[derive(Clone)]
pub(crate) enum OfflineReason {
    Unreachable(String),
    ProjectUnavailable(String),
    AccessLost(String),
    ProjectDeleted(String),
    BusyLock,
}

impl OfflineReason {
    fn from_app(err: &AppError) -> Self {
        match err {
            AppError::Backend(BackendError::AccessLost(msg)) => Self::AccessLost(msg.clone()),
            AppError::Backend(BackendError::ProjectDeleted(msg)) => {
                Self::ProjectDeleted(msg.clone())
            }
            _ if err.is_project_unavailable() => Self::ProjectUnavailable(err.to_string()),
            _ => Self::Unreachable(err.to_string()),
        }
    }

    fn from_err(err: &(dyn std::error::Error + 'static)) -> Self {
        if let Some(app_err) = err.downcast_ref::<AppError>() {
            return Self::from_app(app_err);
        }
        if let Some(backend_err) = err.downcast_ref::<BackendError>() {
            match backend_err {
                BackendError::AccessLost(msg) => return Self::AccessLost(msg.clone()),
                BackendError::ProjectDeleted(msg) => return Self::ProjectDeleted(msg.clone()),
                BackendError::ProjectUnavailable(msg) => {
                    return Self::ProjectUnavailable(msg.clone());
                }
                _ => {}
            }
        }
        Self::Unreachable(err.to_string())
    }
}

pub(crate) fn collect_offline_warning(
    project: &Project,
    as_of_ms: Option<i64>,
    name_project: bool,
    reason: OfflineReason,
    stderr: &mut Vec<String>,
) {
    let as_of = format_as_of(as_of_ms);
    let line = match (reason, &project.source, name_project) {
        (OfflineReason::BusyLock, Some(source), _) => format!(
            "⚠ source `{source}`: project `{}` is in use by another Cadet command; showing `{}` {as_of}",
            project.id, project.id,
        ),
        (OfflineReason::BusyLock, None, _) => format!(
            "⚠ project `{}` is in use by another Cadet command; showing cached data ({as_of})",
            project.id,
        ),
        (OfflineReason::AccessLost(err), Some(source), _) => format!(
            "⚠ source `{source}`, project `{}`: access lost ({}); showing cached data ({as_of})",
            project.id,
            terminal_safe(&err),
        ),
        (OfflineReason::AccessLost(err), None, true) => format!(
            "⚠ project `{}`: access lost ({}); showing cached data ({as_of})",
            project.id,
            terminal_safe(&err),
        ),
        (OfflineReason::AccessLost(err), None, false) => format!(
            "⚠ access lost ({}); showing cached data ({as_of})",
            terminal_safe(&err),
        ),
        (OfflineReason::ProjectDeleted(err), Some(source), _) => format!(
            "⚠ source `{source}`, project `{}`: deleted on source ({}); showing cached data ({as_of})",
            project.id,
            terminal_safe(&err),
        ),
        (OfflineReason::ProjectDeleted(err), None, true) => format!(
            "⚠ project `{}`: deleted on source ({}); showing cached data ({as_of})",
            project.id,
            terminal_safe(&err),
        ),
        (OfflineReason::ProjectDeleted(err), None, false) => format!(
            "⚠ deleted on source ({}); showing cached data ({as_of})",
            terminal_safe(&err),
        ),
        (OfflineReason::ProjectUnavailable(err), Some(source), _) => format!(
            "⚠ source `{source}`, project `{}`: {}; showing cached data ({as_of})",
            project.id,
            terminal_safe(&err),
        ),
        (OfflineReason::ProjectUnavailable(err), None, true) => format!(
            "⚠ project `{}`: {}; showing cached data ({as_of})",
            project.id,
            terminal_safe(&err),
        ),
        (OfflineReason::ProjectUnavailable(err), None, false) => {
            format!("⚠ {}; showing cached data ({as_of})", terminal_safe(&err),)
        }
        (OfflineReason::Unreachable(err), Some(source), _) => format!(
            "⚠ source `{source}` is unreachable ({}); showing `{}` {as_of}",
            terminal_safe(&err),
            project.id,
        ),
        (OfflineReason::Unreachable(err), None, true) => format!(
            "⚠ project `{}`: remote server unreachable ({}); showing cached data ({as_of})",
            project.id,
            terminal_safe(&err),
        ),
        (OfflineReason::Unreachable(err), None, false) => format!(
            "⚠ remote server unreachable ({}); showing cached data ({as_of})",
            terminal_safe(&err),
        ),
    };
    stderr.push(line);
}

fn collect_reconcile_warnings(
    report: &cadet_app::ReconcileReport,
    stderr: &mut Vec<String>,
) -> Vec<String> {
    let incomplete = cadet_app::format_incomplete_warnings(report);
    for line in &incomplete {
        stderr.push(format!("⚠ {}", terminal_safe(line)));
    }
    if report.pending_adoption > 0 {
        stderr.push(format!(
            "⚠ {} note(s) ready to adopt — run `cadet adopt`",
            report.pending_adoption
        ));
    }
    incomplete
}

/// `$EDITOR`, split on whitespace so `EDITOR="code --wait"` works. Falls back
/// to `vi`, the same fallback the Justfile's `conf` recipe uses.
fn spawn_editor(path: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    let editor = match std::env::var("EDITOR") {
        Ok(e) if !e.trim().is_empty() => e,
        _ => "vi".to_string(),
    };
    let mut parts = editor.split_whitespace();
    let program = parts.next().ok_or("EDITOR is blank")?;
    let status = std::process::Command::new(program)
        .args(parts)
        .arg(path)
        .status()
        .map_err(|e| format!("could not launch editor `{editor}`: {e}"))?;
    // Advisory: the file on disk is the truth either way, and a commit with
    // no diff is already a no-op.
    if !status.success() {
        output::write_stderr_line(&format!("⚠ {editor} exited with {status}"));
    }
    Ok(())
}

/// The library deliberately never prints — a caller (here, the CLI) drains
/// whatever a mutating command queued and decides how to show it.
// Keyed by project because `held_back_warning` names no key, so two projects
// can queue identical text about different rows.
pub(crate) fn collect_warnings(app: &App, stderr: &mut Vec<String>) {
    SHOWN_WARNINGS.with(|cell| {
        let mut shown = cell.borrow_mut();
        for w in app.drain_warnings() {
            if shown.insert((app.project().to_string(), w.clone())) {
                stderr.push(format!("⚠ {}", terminal_safe(&w)));
            }
        }
    });
}

// A command that fails or returns early still says which of its changes were not recorded.
pub(crate) struct CollectWarnings<'a>(pub &'a App, pub &'a mut Vec<String>);

impl Drop for CollectWarnings<'_> {
    fn drop(&mut self) {
        collect_warnings(self.0, self.1);
    }
}

/// A warning is the only notice some rows get, and a title or path is
/// whatever the user typed — a carriage return or an ANSI escape carried
/// through would erase the lines naming the other held rows.
pub(crate) fn terminal_safe(s: &str) -> String {
    escaped(s, "")
}

/// A body prints last and in its own block, so a line break there is layout
/// the author meant rather than a row forged above the real ones.
fn terminal_safe_body(s: &str) -> String {
    escaped(s, "\n\t")
}

fn escaped(s: &str, keep: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            c if keep.contains(c) => out.push(c),
            c if c.is_control()
                || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}') =>
            {
                out.push_str(&format!("\\u{{{:04X}}}", c as u32))
            }
            _ => out.push(c),
        }
    }
    out
}

fn load_config_with_remote(
    reg: &Registry,
    project: &Project,
    remote: Option<&dyn SourceBackend>,
) -> Result<(ProjectConfig, String), Box<dyn std::error::Error>> {
    match project.backend {
        BackendKind::Remote => {
            let cfg = match remote {
                Some(r) => r.load_project(),
                None => {
                    let remote = open_remote(reg, project)?;
                    let loaded = remote.load_project();
                    print_remote_warnings(remote.as_ref());
                    loaded
                }
            }
            .map_err(|err| project_error(project, err))?;
            Ok((cfg, project.config_display()))
        }
        BackendKind::Markdown | BackendKind::LocalDb => load_local_config(project),
    }
}

fn load_config_for_app(
    project: &Project,
    app: &App,
) -> Result<(ProjectConfig, String), Box<dyn std::error::Error>> {
    Ok((app.load_project()?, project.config_display()))
}

fn load_local_config(
    project: &Project,
) -> Result<(ProjectConfig, String), Box<dyn std::error::Error>> {
    let config_path = project
        .config_path()
        .ok_or_else(|| format!("project `{}` has no config path", project.id))?;
    let src = project.read_config()?;
    let cfg = parse_project_config(&src, &config_path)?;
    Ok((cfg, config_path.display().to_string()))
}

fn parse_project_config(
    src: &str,
    config_path: &std::path::Path,
) -> Result<ProjectConfig, BackendError> {
    ProjectConfig::parse(src).map_err(|e| BackendError::malformed_project_config(config_path, e))
}

#[derive(Clone, Copy)]
enum AssignmentMode {
    NewTask,
    ExistingTask { today: jiff::civil::Date },
}

/// `label: value` lines, every value aligned to one column past the longest
/// label. With only `state`/`due`/`tags` present this reproduces the fixed
/// two-space layout those lines have always had, so a task carrying no
/// priority and no custom fields prints exactly what it printed before.
fn push_labelled(out: &mut String, rows: &[(String, String)]) {
    let width = rows.iter().map(|(l, _)| l.len()).max().unwrap_or(0) + 2;
    for (label, value) in rows {
        output::push_line(out, format_args!("{:<width$}{value}", format!("{label}:")));
    }
}

struct ListOptions {
    all: bool,
    states: Vec<String>,
    tags: Vec<String>,
    priority: Option<String>,
    due: Option<DueArg>,
    due_before: Option<String>,
    due_after: Option<String>,
    fields: Vec<String>,
    unowned: bool,
    eligible: bool,
}

fn nothing_cached(
    project: &Project,
    reason: &OfflineReason,
    err: Box<dyn std::error::Error>,
) -> Box<dyn std::error::Error> {
    match (&project.source, err.downcast_ref::<AppError>()) {
        (Some(source), Some(AppError::NoCachedProject { .. })) => match reason {
            OfflineReason::AccessLost(msg) => format!(
                "source `{source}` lost access to `{}` ({msg}), and {err}",
                project.id
            )
            .into(),
            OfflineReason::ProjectDeleted(msg) => format!(
                "source `{source}` deleted `{}` ({msg}), and {err}",
                project.id
            )
            .into(),
            OfflineReason::ProjectUnavailable(msg) => {
                format!("source `{source}`: {msg}, and {err}").into()
            }
            OfflineReason::Unreachable(msg) => {
                format!("source `{source}` is unreachable ({msg}), and {err}").into()
            }
            OfflineReason::BusyLock => format!(
                "source `{source}`: project `{}` is in use by another Cadet command, and {err}",
                project.id
            )
            .into(),
        },
        _ => err,
    }
}

struct ListedTasks {
    rows: Vec<TaskSummary>,
    dependencies: BTreeMap<String, Vec<Dependency>>,
    sub_task_counts: BTreeMap<String, SubTaskCounts>,
    default_priority: Priority,
    cached: bool,
    as_of_ms: Option<i64>,
    warnings: Vec<String>,
    hierarchy_hint: Option<ProjectHierarchyHint>,
}

#[derive(Debug)]
struct ProjectHierarchyHint {
    id: String,
    incomplete: bool,
    meta: cadet_core::ScanSubTaskMeta,
}

fn filtered_tasks(
    project: &Project,
    app: &App,
    options: &ListOptions,
    filter: &TaskFilter,
    mut warnings: Vec<String>,
    all_projects: bool,
    stderr: &mut Vec<String>,
) -> Result<ListedTasks, Box<dyn std::error::Error>> {
    let mut tasks = app.list_filtered(options.all, filter)?;
    if options.unowned {
        let uids = match app.unowned_task_uids() {
            Ok(uids) => uids,
            Err(err) => {
                if all_projects
                    && matches!(&err, AppError::Backend(BackendError::UnsafeOwnership(_)))
                    && let Ok((cfg, _)) = load_config_for_app(project, app)
                    && !cfg.fields.iter().any(|field| field.name == "owner")
                {
                    let hint = build_hierarchy_hint(project, app, false);
                    return Err(UnmatchedFilter::with_hint(err.to_string(), hint).into());
                }
                return Err(err.into());
            }
        };
        tasks.retain(|task| TaskUid::parse(&task.uid).is_some_and(|uid| uids.contains(&uid)));
    }
    let dependencies = app.list_dependencies(&mut tasks, options.eligible)?;
    let (sub_task_counts, hierarchy_hint) = if all_projects {
        (
            BTreeMap::new(),
            Some(build_hierarchy_hint(project, app, false)),
        )
    } else {
        let hierarchy = app.list_hierarchy(&tasks)?;
        for w in &hierarchy.warnings {
            collect_note(&format!("⚠ {w}"), stderr);
            if !warnings.contains(w) {
                warnings.push(w.clone());
            }
        }
        (hierarchy.counts, None)
    };
    let default_priority = project_default_priority(app);
    Ok(ListedTasks {
        rows: tasks,
        dependencies,
        sub_task_counts,
        default_priority,
        cached: false,
        as_of_ms: None,
        warnings,
        hierarchy_hint,
    })
}

fn project_default_priority(app: &App) -> Priority {
    app.load_cached_project()
        .or_else(|_| app.load_project())
        .map(|cfg| cfg.priorities.default_priority())
        .unwrap_or(Priority::Normal)
}

fn require_complete_ownership_scan(report: &ReconcileReport) -> Result<(), &'static str> {
    if matches!(
        report.scan_rejected,
        Some(RejectReason::SuspectedIncompleteScan)
    ) || report.held_from_list > 0
    {
        return Err("cannot check ownership while reconciliation is incomplete");
    }
    Ok(())
}

fn list_filter(
    project: &Project,
    app: &App,
    options: &ListOptions,
    today: jiff::civil::Date,
) -> Result<TaskFilter, Box<dyn std::error::Error>> {
    let cfg =
        if options.states.is_empty() && options.fields.is_empty() && options.priority.is_none() {
            None
        } else {
            Some(load_config_for_app(project, app)?)
        };
    list_filter_with_config(options, today, cfg.as_ref().map(|(c, d)| (c, d.as_str())))
}

fn build_hierarchy_hint(project: &Project, app: &App, cached_only: bool) -> ProjectHierarchyHint {
    ProjectHierarchyHint {
        id: project.id.clone(),
        incomplete: cached_only || app.scan_incomplete(),
        meta: if cached_only {
            cadet_core::ScanSubTaskMeta::default()
        } else {
            app.last_scan_sub_task_meta()
        },
    }
}

#[derive(Debug)]
struct UnmatchedFilter {
    message: String,
    hierarchy_hint: Option<ProjectHierarchyHint>,
}

impl UnmatchedFilter {
    fn new(message: String) -> Self {
        Self {
            message,
            hierarchy_hint: None,
        }
    }

    fn with_hint(message: String, hierarchy_hint: ProjectHierarchyHint) -> Self {
        Self {
            message,
            hierarchy_hint: Some(hierarchy_hint),
        }
    }
}

impl std::fmt::Display for UnmatchedFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for UnmatchedFilter {}

fn list_filter_with_config(
    options: &ListOptions,
    today: jiff::civil::Date,
    cfg: Option<(&ProjectConfig, &str)>,
) -> Result<TaskFilter, Box<dyn std::error::Error>> {
    let due_before = options
        .due_before
        .as_ref()
        .map(|due| check_date_bound("due-before", due))
        .transpose()?;
    let due_after = options
        .due_after
        .as_ref()
        .map(|due| check_date_bound("due-after", due))
        .transpose()?;
    let (due_after, due_before) = match options.due {
        None => (due_after, due_before),
        Some(_) if due_before.is_some() || due_after.is_some() => {
            return Err(
                "`--due` and `--due-before`/`--due-after` say the same thing two ways; use one or the other"
                    .into(),
            );
        }
        Some(d) => DueBucket::from(d).bounds(today)?,
    };
    reject_duplicate_names(&options.fields)?;
    for pair in &options.fields {
        let name = assignment_name(pair)?;
        if let Some(msg) = reserved_field_redirect(&name) {
            return Err(msg.into());
        }
    }
    let resolved_priority = match (cfg, &options.priority) {
        (Some((cfg, _)), raw) => {
            for state in &options.states {
                if !cfg.workflow.states.contains(state) {
                    return Err(UnmatchedFilter::new(format!(
                        "unknown state `{state}` — declared state(s): {}",
                        cfg.workflow.states.join(", ")
                    ))
                    .into());
                }
            }
            raw.as_deref()
                .map(|raw| {
                    parse_priority_for(raw, &cfg.priorities).map_err(|err| {
                        Box::<dyn std::error::Error>::from(UnmatchedFilter::new(err))
                    })
                })
                .transpose()?
        }
        (None, _) => None,
    };
    let mut filter = TaskFilter {
        states: options.states.clone(),
        tags: options.tags.clone(),
        priority: resolved_priority,
        due_before,
        due_after,
        fields: Vec::new(),
    };
    if let Some((cfg, config_path)) = cfg {
        for pair in &options.fields {
            let parsed = cadet_core::parse_assignment(cfg, pair).map_err(|e| match e {
                cadet_core::CoreError::UnknownField(name) => Box::<dyn std::error::Error>::from(
                    UnmatchedFilter::new(unknown_field_error(&name, config_path)),
                ),
                other => Box::<dyn std::error::Error>::from(other),
            })?;
            filter.fields.push(parsed);
        }
    }
    Ok(filter)
}

fn list_project(
    project: &Project,
    app: &App,
    options: &ListOptions,
    today: jiff::civil::Date,
    now: i64,
    all_projects: bool,
    stderr: &mut Vec<String>,
) -> Result<ListedTasks, Box<dyn std::error::Error>> {
    let allow_offline =
        project.backend == BackendKind::Remote && !options.unowned && !options.eligible;
    let report = match app.reconcile(now) {
        Ok(r) => r,
        Err(e) if allow_offline && is_cached_read_fallback(&e) => {
            return list_project_offline(
                project,
                app,
                options,
                today,
                all_projects,
                OfflineReason::from_app(&e),
                stderr,
            );
        }
        Err(e) => return Err(reconcile_error(project, e)),
    };
    list_project_reconciled(
        project,
        app,
        &report,
        options,
        today,
        all_projects,
        allow_offline,
        stderr,
    )
}

#[allow(clippy::too_many_arguments)]
fn list_project_reconciled(
    project: &Project,
    app: &App,
    report: &ReconcileReport,
    options: &ListOptions,
    today: jiff::civil::Date,
    all_projects: bool,
    allow_offline: bool,
    stderr: &mut Vec<String>,
) -> Result<ListedTasks, Box<dyn std::error::Error>> {
    let warnings = collect_reconcile_warnings(report, stderr);
    if options.unowned || options.eligible {
        let res = require_complete_ownership_scan(report);
        if all_projects {
            res.map_err(|error| format!("project `{}`: {error}", project.id))?;
        } else {
            res?;
        }
    }
    collect_warnings(app, stderr);
    let filter = match list_filter(project, app, options, today) {
        Ok(f) => f,
        Err(e) if allow_offline && is_unavailable_err(&*e) => {
            return list_project_offline(
                project,
                app,
                options,
                today,
                all_projects,
                OfflineReason::from_err(&*e),
                stderr,
            );
        }
        Err(e) if e.is::<UnmatchedFilter>() => {
            if all_projects {
                let hint = build_hierarchy_hint(project, app, false);
                return Err(UnmatchedFilter::with_hint(e.to_string(), hint).into());
            }
            return Err(e);
        }
        Err(e) if all_projects => return Err(format!("project `{}`: {e}", project.id).into()),
        Err(e) => return Err(e),
    };
    match filtered_tasks(
        project,
        app,
        options,
        &filter,
        warnings,
        all_projects,
        stderr,
    ) {
        Ok(tasks) => Ok(tasks),
        Err(e) if allow_offline && is_unavailable_err(&*e) => list_project_offline(
            project,
            app,
            options,
            today,
            all_projects,
            OfflineReason::from_err(&*e),
            stderr,
        ),
        Err(e) => Err(e),
    }
}

fn list_project_offline(
    project: &Project,
    app: &App,
    options: &ListOptions,
    today: jiff::civil::Date,
    all_projects: bool,
    reason: OfflineReason,
    stderr: &mut Vec<String>,
) -> Result<ListedTasks, Box<dyn std::error::Error>> {
    let mut tasks = list_cached(project, app, options, today, all_projects)
        .map_err(|err| nothing_cached(project, &reason, err))?;
    tasks.cached = true;
    collect_offline_warning(project, tasks.as_of_ms, all_projects, reason, stderr);
    for w in &tasks.warnings {
        collect_note(&format!("⚠ {w}"), stderr);
    }
    Ok(tasks)
}

fn list_cached(
    project: &Project,
    app: &App,
    options: &ListOptions,
    today: jiff::civil::Date,
    all_projects: bool,
) -> Result<ListedTasks, Box<dyn std::error::Error>> {
    app.read_together(|| {
        let cfg = app.load_cached_project()?;
        let config_display = project.config_display();
        let filter = match list_filter_with_config(options, today, Some((&cfg, &config_display))) {
            Ok(f) => f,
            Err(e) if all_projects && e.is::<UnmatchedFilter>() => {
                let hint = ProjectHierarchyHint {
                    id: project.id.clone(),
                    incomplete: true,
                    meta: cadet_core::ScanSubTaskMeta::default(),
                };
                return Err(UnmatchedFilter::with_hint(e.to_string(), hint).into());
            }
            Err(e) => return Err(e),
        };
        let mut rows = app.list_cached_filtered(options.all, &filter)?;
        let dependencies = app.cached_list_dependencies(&mut rows)?;
        let default_priority = cfg.priorities.default_priority();
        let (sub_task_counts, warnings, hierarchy_hint) = if all_projects {
            (
                BTreeMap::new(),
                Vec::new(),
                Some(ProjectHierarchyHint {
                    id: project.id.clone(),
                    incomplete: true,
                    meta: cadet_core::ScanSubTaskMeta::default(),
                }),
            )
        } else {
            let hierarchy = app.cached_list_hierarchy(&rows)?;
            (hierarchy.counts, hierarchy.warnings, None)
        };
        let as_of_ms = app.last_sync_ms()?;
        Ok(ListedTasks {
            rows,
            dependencies,
            sub_task_counts,
            default_priority,
            cached: false,
            as_of_ms,
            warnings,
            hierarchy_hint,
        })
    })
}

struct ShowPayload {
    task: Task,
    default_priority: Priority,
    dependencies: Vec<Dependency>,
    hierarchy: TaskHierarchy,
    json: bool,
    cached: bool,
    as_of: Option<String>,
    warnings: Vec<String>,
}

impl ShowPayload {
    fn render(&self, names: &ProjectNames) -> Result<String, Box<dyn std::error::Error>> {
        format_show(
            names,
            &self.task,
            &self.default_priority,
            &self.dependencies,
            Some(&self.hierarchy),
            self.json,
            self.cached,
            self.as_of.clone(),
            self.warnings.clone(),
            None,
        )
    }
}

struct TreePayload {
    result: cadet_app::TreeResult,
    json: bool,
    cached: bool,
    as_of: Option<String>,
    warnings: Vec<String>,
}

impl TreePayload {
    fn render(
        &self,
        names: &ProjectNames,
        project_id: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        tree::format_tree(
            &self.result,
            names,
            Some(project_id),
            self.json,
            self.cached,
            self.as_of.clone(),
            self.warnings.clone(),
        )
    }
}

enum ShowOutcome {
    Ready(Box<ShowPayload>),
    Transferred(cadet_app::ResolvedTransfer),
}

struct ShowRequest<'a> {
    raw_key: &'a str,
    prefix_assumed_keys: &'a [TaskKey],
    now: i64,
    json: bool,
}

fn show_task(
    names: &ProjectNames,
    project: &Project,
    app: &App,
    req: ShowRequest<'_>,
    stderr: &mut Vec<String>,
) -> Result<ShowOutcome, Box<dyn std::error::Error>> {
    let allow_offline = project.backend == BackendKind::Remote;
    let report = match app.reconcile(req.now) {
        Ok(r) => r,
        Err(e) if allow_offline && is_cached_read_fallback(&e) => {
            return Ok(ShowOutcome::Ready(Box::new(load_show_task_cached(
                names,
                project,
                app,
                req.raw_key,
                req.json,
                OfflineReason::from_app(&e),
                stderr,
            )?)));
        }
        Err(e) => return Err(reconcile_error(project, e)),
    };
    show_task_reconciled(names, project, app, &report, req, allow_offline, stderr)
}

fn show_task_reconciled(
    names: &ProjectNames,
    project: &Project,
    app: &App,
    report: &ReconcileReport,
    req: ShowRequest<'_>,
    allow_offline: bool,
    stderr: &mut Vec<String>,
) -> Result<ShowOutcome, Box<dyn std::error::Error>> {
    let ShowRequest {
        raw_key,
        prefix_assumed_keys,
        now: _,
        json,
    } = req;
    check_fresh_remote_prefix(names, project, app, prefix_assumed_keys)?;
    let warnings = collect_reconcile_warnings(report, stderr);
    collect_warnings(app, stderr);
    let online = (|| -> Result<ShowOutcome, Box<dyn std::error::Error>> {
        let k = match lookup::resolve(app, names, raw_key, Titles::Match)? {
            lookup::KeyMatch::Found(k) => k,
            lookup::KeyMatch::Moved(moved) => return Ok(ShowOutcome::Transferred(*moved)),
        };
        let live = match app.get_by_key(&k) {
            Ok(task) => task,
            Err(AppError::NoSuchKey(_)) => {
                if let Some(moved) = app.resolve_transferred_key(&k)? {
                    return Ok(ShowOutcome::Transferred(moved));
                }
                return Err(AppError::NoSuchKey(k.to_string()).into());
            }
            Err(err) => return Err(err.into()),
        };
        let t = Task {
            key: k.clone(),
            ..live
        };
        let dependencies = app.task_dependencies(&t)?;
        let hierarchy = app.task_hierarchy(&t)?;
        let mut warnings = warnings;
        for w in &hierarchy.warnings {
            collect_note(&format!("⚠ {w}"), stderr);
            if !warnings.contains(w) {
                warnings.push(w.clone());
            }
        }
        let default_priority = project_default_priority(app);
        Ok(ShowOutcome::Ready(Box::new(ShowPayload {
            task: t,
            default_priority,
            dependencies,
            hierarchy,
            json,
            cached: false,
            as_of: None,
            warnings,
        })))
    })();
    match online {
        Ok(outcome) => Ok(outcome),
        Err(e) if allow_offline && is_unavailable_err(&*e) => {
            Ok(ShowOutcome::Ready(Box::new(load_show_task_cached(
                names,
                project,
                app,
                raw_key,
                json,
                OfflineReason::from_err(&*e),
                stderr,
            )?)))
        }
        Err(e) => Err(e),
    }
}

fn load_show_task_cached(
    names: &ProjectNames,
    project: &Project,
    app: &App,
    raw_key: &str,
    json: bool,
    reason: OfflineReason,
    stderr: &mut Vec<String>,
) -> Result<ShowPayload, Box<dyn std::error::Error>> {
    let mut offline_as_of = None;
    let loaded = app.read_together(|| {
        // Check cached config first so a never-synced project reports NoCachedProject instead of NoSuchKey.
        let cfg = app
            .load_cached_project()
            .map_err(|err| nothing_cached(project, &reason, err.into()))?;
        let as_of_ms = app.last_sync_ms()?;
        offline_as_of = Some(as_of_ms);
        let k = parse_key_cached(app, names, raw_key, &cfg.prefix)?;
        let t = app.get_cached_by_key(&k)?;
        let dependencies = app.cached_task_dependencies(&t)?;
        let hierarchy = app.cached_task_hierarchy(&t)?;
        Ok::<_, Box<dyn std::error::Error>>((
            t,
            cfg.priorities.default_priority(),
            dependencies,
            hierarchy,
            as_of_ms,
        ))
    });
    if let Some(as_of_ms) = offline_as_of {
        collect_offline_warning(project, as_of_ms, false, reason, stderr);
    }
    let (task, default_priority, dependencies, hierarchy, as_of_ms) = loaded?;
    for w in &hierarchy.warnings {
        collect_note(&format!("⚠ {w}"), stderr);
    }
    let warnings = hierarchy.warnings.clone();
    Ok(ShowPayload {
        task,
        default_priority,
        dependencies,
        hierarchy,
        json,
        cached: true,
        as_of: as_of_ms.and_then(rfc3339_ms),
        warnings,
    })
}

fn show_task_cached(
    names: &ProjectNames,
    project: &Project,
    app: &App,
    raw_key: &str,
    json: bool,
    reason: OfflineReason,
    stderr: &mut Vec<String>,
) -> Result<String, Box<dyn std::error::Error>> {
    load_show_task_cached(names, project, app, raw_key, json, reason, stderr)?.render(names)
}

fn render_transferred_show(
    reg: &Registry,
    resolved: cadet_app::ResolvedTransfer,
    json: bool,
    now: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    use cadet_app::TransferDestination;

    let from_project = resolved.from_project.clone();
    let from_names = ProjectNames::new(reg, &from_project);
    let from_key = from_names.client_key(&resolved.from_key);
    let destination =
        |id: &str, key: &TaskKey| format!("{id}/{}", ProjectNames::new(reg, id).client_key(key));
    match resolved.destination {
        TransferDestination::Live {
            project: target_id,
            key: _,
            task,
        } => {
            let mut stderr = Vec::new();
            let (live_task, default_priority, deps, hierarchy, warnings) =
                if resolved.from_standalone_remote {
                    (*task, Priority::Normal, Vec::new(), None, Vec::new())
                } else {
                    match find_project(reg, &target_id)? {
                        Some(target_project) => {
                            type LiveDetail = (
                                Task,
                                Priority,
                                Vec<Dependency>,
                                Option<TaskHierarchy>,
                                Vec<String>,
                            );
                            let load_live =
                                |app: &App,
                                 report: &ReconcileReport,
                                 task: &Task,
                                 stderr: &mut Vec<String>|
                                 -> Result<LiveDetail, Box<dyn std::error::Error>> {
                                    let mut warnings =
                                        collect_reconcile_warnings(report, stderr);
                                    collect_warnings(app, stderr);
                                    let live = app
                                        .get_by_uid(&resolved.uid)?
                                        .unwrap_or_else(|| task.clone());
                                    let deps = app.task_dependencies(&live)?;
                                    let hierarchy = app.task_hierarchy(&live)?;
                                    for w in &hierarchy.warnings {
                                        collect_note(&format!("⚠ {w}"), stderr);
                                        if !warnings.contains(w) {
                                            warnings.push(w.clone());
                                        }
                                    }
                                    let default_priority = project_default_priority(app);
                                    Ok((live, default_priority, deps, Some(hierarchy), warnings))
                                };
                            let deadline =
                                std::time::Instant::now() + cadet_registry::PROJECT_LOCK_WAIT_LIMIT;
                            let mut announced = false;
                            let shared = match try_markdown_read_shared(
                                reg,
                                &target_project,
                                deadline,
                                &mut announced,
                                &mut stderr,
                                |app, stderr| {
                                    load_live(app, &ReconcileReport::default(), &task, stderr)
                                },
                            ) {
                                Ok(shared) => shared,
                                Err(err) => {
                                    output::write_stderr_lines(&stderr);
                                    return Err(err);
                                }
                            };
                            if let Some((detail, trailing)) = shared {
                                stderr.extend(trailing);
                                output::write_stderr_lines(&stderr);
                                detail
                            } else {
                                let lock =
                                    lock_project_until(reg, &target_project, deadline, announced)?;
                                let res = (|| -> Result<LiveDetail, Box<dyn std::error::Error>> {
                                    let app = open_app_with_remote(
                                        reg,
                                        &target_project,
                                        &lock,
                                        None,
                                        &mut stderr,
                                    )?;
                                    let report = app.reconcile(now)?;
                                    load_live(&app, &report, &task, &mut stderr)
                                })();
                                drop(lock);
                                output::write_stderr_lines(&stderr);
                                res?
                            }
                        }
                        None => (*task, Priority::Normal, Vec::new(), None, Vec::new()),
                    }
                };
            let stdout = format_show(
                &ProjectNames::new(reg, &target_id),
                &live_task,
                &default_priority,
                &deps,
                hierarchy.as_ref(),
                json,
                false,
                None,
                warnings,
                Some((&from_names, &resolved.from_key)),
            )?;
            output::write_stdout(&stdout).map_err(|e| output::stdout_write_error(e, None))
        }
        TransferDestination::Remote {
            project: target_id,
            key: target_key,
        } => {
            let target = destination(&target_id, &target_key);
            let Some(target_project) = find_project(reg, &target_id)? else {
                return Err(format!(
                    "{from_key} moved to {target}, which is not registered on this machine"
                )
                .into());
            };
            enum RemoteHopOutcome {
                Ready(Box<ShowPayload>),
                Follow(cadet_app::ResolvedTransfer),
                Missing,
            }
            let lock = lock_project(reg, &target_project)?;
            let mut stderr = Vec::new();
            let res = (|| -> Result<RemoteHopOutcome, Box<dyn std::error::Error>> {
                let app = open_app_with_remote(reg, &target_project, &lock, None, &mut stderr)?;
                let report = app.reconcile(now)?;
                let warnings = collect_reconcile_warnings(&report, &mut stderr);
                collect_warnings(&app, &mut stderr);
                if let Some(live) = app.get_by_uid(&resolved.uid)? {
                    let deps = app.task_dependencies(&live)?;
                    let hierarchy = app.task_hierarchy(&live)?;
                    let mut warnings = warnings;
                    for w in &hierarchy.warnings {
                        collect_note(&format!("⚠ {w}"), &mut stderr);
                        if !warnings.contains(w) {
                            warnings.push(w.clone());
                        }
                    }
                    let default_priority = project_default_priority(&app);
                    return Ok(RemoteHopOutcome::Ready(Box::new(ShowPayload {
                        task: live,
                        default_priority,
                        dependencies: deps,
                        hierarchy,
                        json,
                        cached: false,
                        as_of: None,
                        warnings,
                    })));
                }
                if let Some(mut further) = app.resolve_transferred_key(&target_key)?
                    && further.uid == resolved.uid
                {
                    further.from_project = from_project.clone();
                    further.from_key = resolved.from_key.clone();
                    return Ok(RemoteHopOutcome::Follow(further));
                }
                Ok(RemoteHopOutcome::Missing)
            })();
            drop(lock);
            output::write_stderr_lines(&stderr);
            match res {
                Ok(RemoteHopOutcome::Ready(payload)) => {
                    let stdout = format_show(
                        &ProjectNames::new(reg, &target_id),
                        &payload.task,
                        &payload.default_priority,
                        &payload.dependencies,
                        Some(&payload.hierarchy),
                        payload.json,
                        payload.cached,
                        payload.as_of,
                        payload.warnings,
                        Some((&from_names, &resolved.from_key)),
                    )?;
                    output::write_stdout(&stdout).map_err(|e| output::stdout_write_error(e, None))
                }
                Ok(RemoteHopOutcome::Follow(further)) => {
                    render_transferred_show(reg, further, json, now)
                }
                Ok(RemoteHopOutcome::Missing) => Err(format!(
                    "{from_key} moved to {target}, where it is no longer present"
                )
                .into()),
                Err(e) => {
                    Err(format!("{from_key} moved to {target}, which cannot be read: {e}").into())
                }
            }
        }
        TransferDestination::Hidden => {
            Err(format!("{from_key} moved to a project this server does not show").into())
        }
        TransferDestination::DeletedAt {
            project: target_id,
            key: target_key,
        } => Err(format!(
            "{from_key} moved to {}, where it is no longer present",
            destination(&target_id, &target_key)
        )
        .into()),
        TransferDestination::Unreadable {
            project: target_id,
            key: target_key,
            reason,
        } => Err(format!(
            "{from_key} moved to {}, which cannot be read: {reason}",
            destination(&target_id, &target_key)
        )
        .into()),
        TransferDestination::RecordedOnly {
            project: target_id,
            key: target_key,
        } => Err(format!(
            "{from_key} moved to {} (project `{target_id}` is not on this machine)",
            destination(&target_id, &target_key)
        )
        .into()),
    }
}

fn parent_label(names: &ProjectNames, parent: &ParentLink) -> String {
    let raw_target = names.client_key_text(
        parent.project.as_deref(),
        parent.key.as_deref().unwrap_or(&parent.uid),
    );
    let target = match &parent.project {
        Some(project) => format!("{project}/{raw_target}"),
        None => raw_target.to_string(),
    };
    if let Some(reason) = parent.reason {
        let title = parent
            .title
            .as_deref()
            .filter(|t| !t.is_empty())
            .map(|t| format!("  {t}"))
            .unwrap_or_default();
        let reason_text = match reason {
            "unshared_project" => "in another project not shared by this server",
            other => other,
        };
        return format!("{target}{title} ({reason_text})");
    }
    let title = parent.title.as_deref().unwrap_or("");
    let state = parent.state.as_deref().unwrap_or("unknown");
    format!("{target}  {title} ({state})")
}

#[allow(clippy::too_many_arguments)]
fn format_show(
    names: &ProjectNames,
    t: &Task,
    default_priority: &Priority,
    dependencies: &[Dependency],
    hierarchy: Option<&TaskHierarchy>,
    json: bool,
    cached: bool,
    as_of: Option<String>,
    warnings: Vec<String>,
    moved_from: Option<(&ProjectNames, &TaskKey)>,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut out = String::new();
    if json {
        let mut payload = json::ShowOutput::new(json::TaskOutput::from_task(
            names,
            t,
            dependencies,
            hierarchy,
        ))
        .with_revision(revision(t))
        .with_meta(cached, as_of, warnings);
        if let Some((from_proj, from_key)) = moved_from {
            payload = payload.with_moved_from(from_proj, from_key);
        }
        output::push_line(
            &mut out,
            format_args!("{}", serde_json::to_string(&payload)?),
        );
        return Ok(out);
    }
    let key = names.client_key(&t.key);
    if let Some((from, from_key)) = moved_from {
        output::push_line(
            &mut out,
            format_args!(
                "{} is now {}/{}",
                terminal_safe(&from.client_key(from_key).to_string()),
                terminal_safe(&names.id),
                terminal_safe(&key.to_string()),
            ),
        );
    }
    output::push_line(
        &mut out,
        format_args!(
            "{}  {}",
            terminal_safe(&key.to_string()),
            terminal_safe(&t.title)
        ),
    );
    let mut rows = Vec::new();
    if let Some(name) = names.name() {
        rows.push(("project".to_string(), name.to_string()));
    }
    if key.as_ref() != &t.key {
        rows.push(("server key".to_string(), t.key.to_string()));
    }
    rows.push(("state".to_string(), t.state.clone()));
    // Omit the project's default priority so it does not repeat on every task.
    if &t.priority != default_priority {
        rows.push(("priority".to_string(), t.priority.as_str().to_string()));
    }
    if let Some(d) = &t.due {
        rows.push(("due".to_string(), d.clone()));
    }
    if !t.tags.is_empty() {
        rows.push(("tags".to_string(), t.tags.join(", ")));
    }
    if let Some(parent) = hierarchy.and_then(|h| h.parent.as_ref()) {
        rows.push(("parent".to_string(), parent_label(names, parent)));
    }
    // `fields` is a `BTreeMap`, so this order is already stable
    // across runs without a sort.
    for (name, value) in &t.fields {
        rows.push((name.clone(), render_field_value(value)));
    }
    if let Some(counts) = hierarchy.and_then(|h| h.counts).filter(|c| c.total > 0) {
        let suffix = if counts.incomplete {
            " (incomplete)"
        } else {
            ""
        };
        rows.push((
            "sub-tasks".to_string(),
            format!("{}/{} done{suffix}", counts.done, counts.total),
        ));
    }
    // Every label and value here is hand-written frontmatter, which
    // nothing validates at read time.
    let rows: Vec<(String, String)> = rows
        .into_iter()
        .map(|(label, value)| (terminal_safe(&label), terminal_safe(&value)))
        .collect();
    push_labelled(&mut out, &rows);
    if let Some(h) = hierarchy {
        for child in &h.sub_tasks {
            let shown = names.client_key_text(child.project.as_deref(), &child.key);
            let key = match &child.project {
                Some(project) => format!("{project}/{shown}"),
                None => shown.into_owned(),
            };
            output::push_line(
                &mut out,
                format_args!(
                    "  {}  {}  {}",
                    terminal_safe(&key),
                    terminal_safe(&child.state),
                    terminal_safe(&child.title)
                ),
            );
        }
    }
    for dependency in dependencies {
        output::push_line(
            &mut out,
            format_args!("  {}", terminal_safe(&dependency_label(names, dependency))),
        );
    }
    let body = trim_blank_lines(&t.body);
    if !body.is_empty() {
        output::push_line(&mut out, format_args!("\n{}", terminal_safe_body(body)));
    }
    Ok(out)
}

fn column_width<'a>(min: usize, values: impl Iterator<Item = &'a str>) -> usize {
    values
        .map(|value| value.chars().count())
        .max()
        .unwrap_or(0)
        .max(min)
}

#[cfg(test)]
fn task_rows(tasks: &[TaskSummary]) -> Vec<String> {
    task_rows_with_default(&ProjectNames::default(), tasks, &Priority::Normal)
}

fn task_rows_with_default(
    names: &ProjectNames,
    tasks: &[TaskSummary],
    default_priority: &Priority,
) -> Vec<String> {
    let show_priority = tasks.iter().any(|t| &t.priority != default_priority);
    let rows = tasks
        .iter()
        .map(|t| {
            let priority = if &t.priority == default_priority {
                String::new()
            } else {
                terminal_safe(t.priority.as_str())
            };
            (
                terminal_safe(&names.client_key(&t.key).to_string()),
                terminal_safe(&t.state),
                priority,
                terminal_safe(&t.title),
            )
        })
        .collect::<Vec<_>>();
    let key_width = column_width(10, rows.iter().map(|(key, _, _, _)| key.as_str()));
    let state_width = column_width(8, rows.iter().map(|(_, state, _, _)| state.as_str()));
    let priority_width = column_width(5, rows.iter().map(|(_, _, priority, _)| priority.as_str()));

    rows.into_iter()
        .map(|(key, state, priority, title)| {
            if show_priority {
                format!(
                    "{:<key_width$} {:<state_width$} {:<priority_width$} {}",
                    key, state, priority, title
                )
            } else {
                format!("{:<key_width$} {:<state_width$} {}", key, state, title)
            }
        })
        .collect()
}

fn dependency_label(names: &ProjectNames, dependency: &Dependency) -> String {
    let key = names.dependency_key(dependency);
    let raw_target = key.as_deref().unwrap_or(&dependency.uid);
    let target = match &dependency.project {
        Some(project) => format!("{project}/{raw_target}"),
        None => raw_target.to_string(),
    };
    let title = dependency.title.as_deref().unwrap_or("");
    match dependency.reason {
        Some(reason) => format!("waiting for {target} {title} ({reason})"),
        None => format!(
            "depends on {target} {title} ({})",
            dependency.state.as_deref().unwrap_or("unknown")
        ),
    }
}

fn format_list(
    names: &ProjectNames,
    tasks: &ListedTasks,
    json: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut out = String::new();
    if json {
        let items = tasks
            .rows
            .iter()
            .map(|task| {
                json::TaskSummaryOutput::from_summary(
                    names,
                    task,
                    tasks
                        .dependencies
                        .get(&task.uid)
                        .map(Vec::as_slice)
                        .unwrap_or_default(),
                    tasks.sub_task_counts.get(&task.uid).copied(),
                )
            })
            .collect();
        let as_of = tasks.as_of_ms.and_then(rfc3339_ms);
        output::push_line(
            &mut out,
            format_args!(
                "{}",
                serde_json::to_string(&json::ListOutput::new(items).with_meta(
                    tasks.cached,
                    as_of,
                    tasks.warnings.clone(),
                ))?
            ),
        );
    } else {
        if tasks.rows.is_empty() {
            output::push_line(&mut out, format_args!("no tasks"));
        }
        push_task_rows(&mut out, names, tasks);
    }
    Ok(out)
}

fn push_task_rows(out: &mut String, names: &ProjectNames, tasks: &ListedTasks) {
    for (row, task) in task_rows_with_default(names, &tasks.rows, &tasks.default_priority)
        .into_iter()
        .zip(&tasks.rows)
    {
        if let Some(counts) = tasks.sub_task_counts.get(&task.uid).filter(|c| c.total > 0) {
            let plus = if counts.incomplete { "+" } else { "" };
            output::push_line(
                out,
                format_args!("{row} [{}/{}{plus}]", counts.done, counts.total),
            );
        } else {
            output::push_line(out, format_args!("{row}"));
        }
        if let Some(dependencies) = tasks.dependencies.get(&task.uid) {
            for dependency in dependencies {
                output::push_line(
                    out,
                    format_args!("  {}", terminal_safe(&dependency_label(names, dependency))),
                );
            }
        }
    }
}

fn push_source_warning(warnings: &mut Vec<String>, message: String) {
    output::write_stderr_line(&format!("⚠ {}", terminal_safe(&message)));
    warnings.push(message);
}

#[allow(clippy::too_many_arguments)]
fn list_sources(
    reg: &Registry,
    options: &ListOptions,
    today: jiff::civil::Date,
    now: i64,
    warnings: &mut Vec<String>,
    any_matched: &mut bool,
    first_unmatched: &mut Option<String>,
    extra_hints: &mut Vec<ProjectHierarchyHint>,
    had_broken: &mut bool,
) -> Result<Vec<(String, ListedTasks)>, Box<dyn std::error::Error>> {
    if let Some(error) = &reg.sources_error {
        *had_broken = true;
        push_source_warning(
            warnings,
            format!("{error}; tasks of every source are left out"),
        );
    }
    if reg.sources.is_empty() {
        return Ok(Vec::new());
    }
    list_filter_with_config(options, today, None)?;
    let adapters = adapters();
    let mut answers: BTreeMap<_, _> =
        cadet_sources::refresh_sources_with_adapters(reg, now, &adapters, &print_note)
            .into_iter()
            .collect();
    let mut groups = Vec::new();
    for source in cadet_sources::known_sources_with_adapters(reg, &adapters)? {
        match answers.remove(&source.name).unwrap_or(Ok(())) {
            Ok(()) => {
                if source.completeness.is_partial() {
                    let detail = source
                        .completeness
                        .reason()
                        .map(|r| format!(" ({r})"))
                        .unwrap_or_default();
                    push_source_warning(
                        warnings,
                        format!(
                            "source `{}` returned a partial project list{detail}; cached projects kept",
                            source.name
                        ),
                    );
                }
                for known in &source.projects {
                    if matches!(
                        known.access,
                        cadet_sources::ProjectAccess::LostAccess
                            | cadet_sources::ProjectAccess::Deleted
                    ) {
                        *had_broken = true;
                        let label = known.access.status_label().unwrap_or("unavailable");
                        push_source_warning(
                            warnings,
                            format!(
                                "source `{}`: `{}` ({label}); showing cached tasks if available",
                                source.name, known.project.id
                            ),
                        );
                        if !options.unowned && !options.eligible {
                            let cached = cadet_sources::open_cached_with_adapters(
                                reg,
                                &known.project,
                                &adapters,
                            )
                            .map_err(Box::<dyn std::error::Error>::from)
                            .and_then(|app| match app {
                                Some(app) => {
                                    let mut tasks =
                                        list_cached(&known.project, &app, options, today, true)?;
                                    tasks.cached = true;
                                    Ok(Some(tasks))
                                }
                                None => Ok(None),
                            });
                            match cached {
                                Ok(Some(tasks)) => {
                                    *any_matched = true;
                                    groups.push((known.project.id.clone(), tasks));
                                }
                                Ok(None) => {}
                                Err(err) if err.is::<UnmatchedFilter>() => {
                                    first_unmatched.get_or_insert_with(|| {
                                        format!("project `{}`: {err}", known.project.id)
                                    });
                                }
                                Err(err) => push_source_warning(
                                    warnings,
                                    format!(
                                        "source `{}`: cached tasks of `{}` could not be read: {err}",
                                        source.name, known.project.id
                                    ),
                                ),
                            }
                        }
                        continue;
                    }
                    let project = &known.project;
                    match list_source_project(reg, project, options, today, now) {
                        Ok(tasks) => {
                            *any_matched = true;
                            groups.push((project.id.clone(), tasks));
                        }
                        Err(err) if err.is::<UnmatchedFilter>() => {
                            first_unmatched
                                .get_or_insert_with(|| format!("project `{}`: {err}", project.id));
                            if let Ok(unmatched) = err.downcast::<UnmatchedFilter>()
                                && let Some(hint) = unmatched.hierarchy_hint
                            {
                                extra_hints.push(hint);
                            }
                        }
                        Err(err) => {
                            *had_broken = true;
                            push_source_warning(
                                warnings,
                                format!(
                                    "source `{}`: tasks of `{}` are left out: {err}",
                                    source.name, project.id
                                ),
                            );
                        }
                    }
                }
            }
            Err(
                err @ (SourceError::Unreachable(_)
                | SourceError::ProjectUnavailable(_)
                | SourceError::RateLimited { .. }),
            ) if !options.unowned && !options.eligible => {
                *had_broken = true;
                push_source_warning(warnings, format!("{err}; showing its cached tasks"));
                groups.extend(cached_source_tasks(
                    reg,
                    &source,
                    options,
                    today,
                    warnings,
                    any_matched,
                    first_unmatched,
                    extra_hints,
                    had_broken,
                ));
            }
            Err(err) => {
                *had_broken = true;
                push_source_warning(warnings, format!("{err}; its tasks are left out"));
            }
        }
    }
    Ok(groups)
}

fn list_source_project(
    reg: &Registry,
    project: &Project,
    options: &ListOptions,
    today: jiff::civil::Date,
    now: i64,
) -> Result<ListedTasks, Box<dyn std::error::Error>> {
    let allow_offline = !options.unowned && !options.eligible;
    let mut stderr = Vec::new();
    let res = match lock_for_read(reg, project, allow_offline)? {
        ReadAccess::Locked(lock, has_cache) => {
            let res = open_app_for_read(reg, project, &lock, has_cache, None, &mut stderr)
                .and_then(|app| {
                    let res = list_project(project, &app, options, today, now, true, &mut stderr);
                    collect_warnings(&app, &mut stderr);
                    res
                });
            drop(lock);
            res
        }
        ReadAccess::Cached { app } => list_project_offline(
            project,
            &app,
            options,
            today,
            true,
            OfflineReason::BusyLock,
            &mut stderr,
        ),
    };
    output::write_stderr_lines(&stderr);
    res.map_err(|err| explain(reg, project, err))
}

// The source has just failed to answer, so asking it again for each project would only add waiting.
#[allow(clippy::too_many_arguments)]
fn cached_source_tasks(
    reg: &Registry,
    source: &KnownSource,
    options: &ListOptions,
    today: jiff::civil::Date,
    warnings: &mut Vec<String>,
    any_matched: &mut bool,
    first_unmatched: &mut Option<String>,
    extra_hints: &mut Vec<ProjectHierarchyHint>,
    had_broken: &mut bool,
) -> Vec<(String, ListedTasks)> {
    if source.projects.is_empty() {
        output::write_stderr_line(&format!(
            "  no project of `{}` has been seen yet",
            source.name
        ));
    }
    let cached = |project: &Project| -> Result<_, Box<dyn std::error::Error>> {
        let app = cadet_sources::open_cached_with_adapters(reg, project, &adapters())?
            .ok_or_else(|| AppError::NoCachedProject(project.id.clone()))?;
        let mut tasks = list_cached(project, &app, options, today, true)?;
        tasks.cached = true;
        let as_of = format_as_of(tasks.as_of_ms);
        Ok((tasks, as_of))
    };
    source
        .projects
        .iter()
        .filter_map(|known| {
            let id = &known.project.id;
            match cached(&known.project) {
                Ok((tasks, as_of)) => {
                    *any_matched = true;
                    output::write_stderr_line(&format!("  `{id}` {as_of}"));
                    for w in &tasks.warnings {
                        output::write_stderr_line(&format!("⚠ {}", terminal_safe(w)));
                    }
                    Some((id.clone(), tasks))
                }
                Err(err) if err.is::<UnmatchedFilter>() => {
                    first_unmatched.get_or_insert_with(|| format!("project `{id}`: {err}"));
                    if let Ok(unmatched) = err.downcast::<UnmatchedFilter>()
                        && let Some(hint) = unmatched.hierarchy_hint
                    {
                        extra_hints.push(hint);
                    }
                    None
                }
                Err(err) => {
                    *had_broken = true;
                    warnings.push(format!("`{id}` is left out: {err}"));
                    output::write_stderr_line(&format!(
                        "  `{id}` is left out: {}",
                        terminal_safe(&err.to_string())
                    ));
                    None
                }
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn tree_task(
    reg: &Registry,
    names: &ProjectNames,
    project: &Project,
    app: &App,
    raw_key: Option<&str>,
    all: bool,
    all_projects: bool,
    prefix_assumed_keys: &[TaskKey],
    now: i64,
    json: bool,
    stderr: &mut Vec<String>,
) -> Result<TreePayload, Box<dyn std::error::Error>> {
    let allow_offline = project.backend == BackendKind::Remote;
    let report = match app.reconcile(now) {
        Ok(r) => r,
        Err(e) if allow_offline && is_cached_read_fallback(&e) => {
            return load_tree_task_cached(
                names,
                project,
                app,
                raw_key,
                all,
                all_projects,
                json,
                OfflineReason::from_app(&e),
                stderr,
            );
        }
        Err(e) => return Err(reconcile_error(project, e)),
    };
    tree_task_reconciled(
        reg,
        names,
        project,
        app,
        &report,
        raw_key,
        all,
        all_projects,
        prefix_assumed_keys,
        json,
        allow_offline,
        stderr,
    )
}

#[allow(clippy::too_many_arguments)]
fn tree_task_reconciled(
    reg: &Registry,
    names: &ProjectNames,
    project: &Project,
    app: &App,
    report: &ReconcileReport,
    raw_key: Option<&str>,
    all: bool,
    all_projects: bool,
    prefix_assumed_keys: &[TaskKey],
    json: bool,
    allow_offline: bool,
    stderr: &mut Vec<String>,
) -> Result<TreePayload, Box<dyn std::error::Error>> {
    check_fresh_remote_prefix(names, project, app, prefix_assumed_keys)?;
    let warnings = collect_reconcile_warnings(report, stderr);
    collect_warnings(app, stderr);
    let online = (|| -> Result<TreePayload, Box<dyn std::error::Error>> {
        let root_key = raw_key.map(|k| parse_key(reg, app, names, k)).transpose()?;
        let result = app.build_tree(root_key.as_ref(), all, all_projects)?;
        for w in &result.warnings {
            collect_note(&format!("⚠ {w}"), stderr);
        }
        Ok(TreePayload {
            result,
            json,
            cached: false,
            as_of: None,
            warnings,
        })
    })();
    match online {
        Ok(payload) => Ok(payload),
        Err(e) if allow_offline && is_unavailable_err(&*e) => load_tree_task_cached(
            names,
            project,
            app,
            raw_key,
            all,
            all_projects,
            json,
            OfflineReason::from_err(&*e),
            stderr,
        ),
        Err(e) => Err(e),
    }
}

#[allow(clippy::too_many_arguments)]
fn load_tree_task_cached(
    names: &ProjectNames,
    project: &Project,
    app: &App,
    raw_key: Option<&str>,
    all: bool,
    all_projects: bool,
    json: bool,
    reason: OfflineReason,
    stderr: &mut Vec<String>,
) -> Result<TreePayload, Box<dyn std::error::Error>> {
    let mut offline_as_of = None;
    let loaded = app.read_together(|| {
        let cfg = app
            .load_cached_project()
            .map_err(|err| nothing_cached(project, &reason, err.into()))?;
        let as_of_ms = app.last_sync_ms()?;
        offline_as_of = Some(as_of_ms);
        let root_key = raw_key
            .map(|k| parse_key_cached(app, names, k, &cfg.prefix))
            .transpose()?;
        let result = app.build_cached_tree(root_key.as_ref(), all, all_projects)?;
        Ok::<_, Box<dyn std::error::Error>>((result, as_of_ms))
    });
    if let Some(as_of_ms) = offline_as_of {
        collect_offline_warning(project, as_of_ms, false, reason, stderr);
    }
    let (result, as_of_ms) = loaded?;
    for w in &result.warnings {
        collect_note(&format!("⚠ {w}"), stderr);
    }
    Ok(TreePayload {
        result,
        json,
        cached: true,
        as_of: as_of_ms.and_then(rfc3339_ms),
        warnings: Vec::new(),
    })
}

#[allow(clippy::too_many_arguments)]
fn tree_task_cached(
    names: &ProjectNames,
    project: &Project,
    app: &App,
    raw_key: Option<&str>,
    all: bool,
    all_projects: bool,
    json: bool,
    reason: OfflineReason,
    stderr: &mut Vec<String>,
) -> Result<String, Box<dyn std::error::Error>> {
    load_tree_task_cached(
        names,
        project,
        app,
        raw_key,
        all,
        all_projects,
        json,
        reason,
        stderr,
    )?
    .render(names, &project.id)
}

fn tree_all_projects(
    reg: &Registry,
    all: bool,
    now: i64,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut collected: Vec<cadet_app::MultiProjectInput> = Vec::new();
    let mut global_incomplete = false;
    let mut warnings: Vec<String> = Vec::new();
    let mut had_broken = false;
    let mut any_cached = false;
    let mut oldest_as_of_ms: Option<i64> = None;

    let mut all_projects_list: Vec<Project> = reg.projects.clone();
    if let Some(error) = &reg.sources_error {
        global_incomplete = true;
        push_source_warning(
            &mut warnings,
            format!("{error}; tasks of every source are left out"),
        );
    }
    if !reg.sources.is_empty() {
        let adapters = adapters();
        let mut answers: BTreeMap<_, _> =
            cadet_sources::refresh_sources_with_adapters(reg, now, &adapters, &print_note)
                .into_iter()
                .collect();
        for source in cadet_sources::known_sources_with_adapters(reg, &adapters)? {
            match answers.remove(&source.name).unwrap_or(Ok(())) {
                Ok(()) => {
                    if source.completeness.is_partial() {
                        global_incomplete = true;
                        let detail = source
                            .completeness
                            .reason()
                            .map(|r| format!(" ({r})"))
                            .unwrap_or_default();
                        push_source_warning(
                            &mut warnings,
                            format!(
                                "source `{}` returned a partial project list{detail}; cached projects kept",
                                source.name
                            ),
                        );
                    }
                    for known in source.projects {
                        all_projects_list.push(known.project);
                    }
                }
                Err(err) => {
                    global_incomplete = true;
                    push_source_warning(&mut warnings, format!("{err}; its tasks are left out"));
                }
            }
        }
    }

    for project in &all_projects_list {
        let mut stderr = Vec::new();
        let allow_offline = project.backend == BackendKind::Remote;
        let deadline = std::time::Instant::now() + cadet_registry::PROJECT_LOCK_WAIT_LIMIT;
        let mut announced = false;
        let shared = try_markdown_read_shared(
            reg,
            project,
            deadline,
            &mut announced,
            &mut stderr,
            |app, stderr| {
                collect_warnings(app, stderr);
                let cfg = app.load_cached_project().or_else(|_| app.load_project())?;
                let tasks = app.reconciled_tasks()?;
                let meta = app.last_scan_sub_task_meta();
                Ok((cfg, tasks, false, meta, Vec::new(), false, None))
            },
        );
        let res =
            match shared {
                Ok(Some((loaded, trailing))) => {
                    stderr.extend(trailing);
                    Ok(loaded)
                }
                Err(err) => Err(err),
                Ok(None) => {
                    let access = if project.backend == BackendKind::Markdown {
                        lock_project_until(reg, project, deadline, announced)
                            .map(|lock| ReadAccess::Locked(lock, false))
                            .map_err(Into::into)
                    } else {
                        lock_for_read(reg, project, allow_offline)
                    };
                    match access {
                        Ok(ReadAccess::Locked(lock, has_cache)) => {
                            let res = open_app_for_read(
                                reg,
                                project,
                                &lock,
                                has_cache,
                                None,
                                &mut stderr,
                            )
                            .and_then(|app| match app.reconcile(now) {
                                Ok(report) => {
                                    let rw = collect_reconcile_warnings(&report, &mut stderr);
                                    collect_warnings(&app, &mut stderr);
                                    let cfg = app
                                        .load_cached_project()
                                        .or_else(|_| app.load_project())?;
                                    let tasks = app.reconciled_tasks()?;
                                    let meta = app.last_scan_sub_task_meta();
                                    Ok((cfg, tasks, report.incomplete_scan, meta, rw, false, None))
                                }
                                Err(err) if allow_offline && is_cached_read_fallback(&err) => {
                                    let reason = OfflineReason::from_app(&err);
                                    let (cfg, tasks, as_of_ms) = app.read_together(|| {
                                        let cfg = app.load_cached_project()?;
                                        let tasks = app.reconciled_tasks()?;
                                        let as_of_ms = app.last_sync_ms()?;
                                        Ok::<_, cadet_app::AppError>((cfg, tasks, as_of_ms))
                                    })?;
                                    collect_offline_warning(
                                        project,
                                        as_of_ms,
                                        true,
                                        reason,
                                        &mut stderr,
                                    );
                                    Ok((
                                        cfg,
                                        tasks,
                                        true,
                                        cadet_core::ScanSubTaskMeta::default(),
                                        Vec::new(),
                                        true,
                                        as_of_ms,
                                    ))
                                }
                                Err(err) => Err(err.into()),
                            });
                            drop(lock);
                            res
                        }
                        Ok(ReadAccess::Cached { app }) => {
                            let loaded = app.read_together(|| -> Result<_, cadet_app::AppError> {
                                let cfg = app.load_cached_project()?;
                                let tasks = app.reconciled_tasks()?;
                                let as_of_ms = app.last_sync_ms()?;
                                Ok((cfg, tasks, as_of_ms))
                            });
                            match loaded {
                                Ok((cfg, tasks, as_of_ms)) => {
                                    collect_offline_warning(
                                        project,
                                        as_of_ms,
                                        true,
                                        OfflineReason::BusyLock,
                                        &mut stderr,
                                    );
                                    Ok((
                                        cfg,
                                        tasks,
                                        true,
                                        cadet_core::ScanSubTaskMeta::default(),
                                        Vec::new(),
                                        true,
                                        as_of_ms,
                                    ))
                                }
                                Err(err) => Err(err.into()),
                            }
                        }
                        Err(err) => Err(err),
                    }
                }
            };
        output::write_stderr_lines(&stderr);
        match res {
            Ok((cfg, tasks, incomplete, meta, rw, cached, as_of_ms)) => {
                if cached {
                    any_cached = true;
                    if let Some(ms) = as_of_ms {
                        oldest_as_of_ms = Some(oldest_as_of_ms.map_or(ms, |cur| cur.min(ms)));
                    }
                }
                for w in rw {
                    if !warnings.contains(&w) {
                        warnings.push(w);
                    }
                }
                collected.push(cadet_app::MultiProjectInput {
                    id: project.id.clone(),
                    cfg,
                    tasks,
                    incomplete,
                    meta,
                });
            }
            Err(err) => {
                had_broken = true;
                global_incomplete = true;
                let msg = format_broken_project_warning(&project.id, &err);
                output::write_stderr_line(&format!("⚠ {}", escaped(&msg, "\n\t")));
                warnings.push(msg);
            }
        }
    }

    let mut result = cadet_app::multi_project_tree(&collected, global_incomplete, all);
    for w in &result.warnings {
        output::write_stderr_line(&format!("⚠ {w}"));
    }
    warnings.extend(result.warnings);
    result.warnings = warnings;
    let stdout = tree::format_tree(
        &result,
        &ProjectNames::all(reg),
        None,
        json,
        any_cached,
        oldest_as_of_ms.and_then(rfc3339_ms),
        Vec::new(),
    )?;
    output::write_stdout(&stdout).map_err(|e| output::stdout_write_error(e, None))?;
    if had_broken {
        return Err(SilentFailure.into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn resolve_dependency_link(
    reg: &Registry,
    project: &Project,
    app: &App,
    names: &ProjectNames,
    raw: &str,
    explicit_flag: bool,
    add: bool,
    keys: &mut Option<cadet_sources::ServerKeys>,
) -> Result<DependencyLink, Box<dyn std::error::Error>> {
    let req = raw.trim();
    if let Some((proj_id, key_str)) = req.rsplit_once('/') {
        let target_key =
            TaskKey::parse(key_str.trim()).ok_or_else(|| format!("`{req}` is not a task key"))?;
        return Ok(names.dependency_link_target(
            app,
            Some(proj_id.trim()),
            &target_key,
            add,
            keys,
        )?);
    }
    if let Some(target_key) = TaskKey::parse(req) {
        let cfg = app.load_project()?;
        let alias = cfg.resolve_alias_key(&target_key);
        let is_transferred = || -> Result<bool, Box<dyn std::error::Error>> {
            Ok(app
                .list_transfers()?
                .records
                .iter()
                .any(|r| r.from_key == target_key || alias.as_ref() == Some(&r.from_key)))
        };
        if (project.backend == BackendKind::Remote && names.has_prefixes())
            || (!app.has_key(&target_key)?
                && (!cfg.has_prefix_ignore_case(&target_key.prefix)
                    || project.backend == BackendKind::Remote
                    || is_transferred()?))
        {
            let named_project =
                if explicit_flag && names.is_server_key(app, &target_key, keys.as_ref())? {
                    Some(project.id.as_str())
                } else {
                    None
                };
            return Ok(names.dependency_link_target(app, named_project, &target_key, add, keys)?);
        }
    }
    let target = if let Some(num_str) = lookup::parse_number(req)
        && let Ok(num) = num_str.parse::<u32>()
        && let target_key = lookup::key_for_number(app, names, num, keys)?
        && !app.has_key(&target_key)?
    {
        if project.backend == BackendKind::Remote {
            target_key
        } else {
            let cfg = app.load_project()?;
            let records = app.list_transfers()?.records;
            if let Some(matched) = cfg.all_prefixes().find_map(|prefix| {
                let candidate = TaskKey::new(prefix, num);
                records
                    .iter()
                    .any(|r| r.from_key == candidate)
                    .then_some(candidate)
            }) {
                matched
            } else {
                lookup::resolve_key(reg, app, names, raw, Titles::Match, keys)?
            }
        }
    } else {
        lookup::resolve_key(reg, app, names, raw, Titles::Match, keys)?
    };
    Ok(if add {
        app.dependency_link_target(&target)?
    } else {
        app.dependency_link_target_for_remove(&target)?
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_link(
    reg: &Registry,
    project: &Project,
    app: &App,
    names: &ProjectNames,
    raw: &str,
    explicit_flag: bool,
    add: bool,
    keys: &mut Option<cadet_sources::ServerKeys>,
) -> Result<TaskUid, Box<dyn std::error::Error>> {
    let req = raw.trim();
    if let Some((proj_id, key_str)) = req.rsplit_once('/') {
        let target_key =
            TaskKey::parse(key_str.trim()).ok_or_else(|| format!("`{req}` is not a task key"))?;
        return Ok(names.dependency_target(app, Some(proj_id.trim()), &target_key, add, keys)?);
    }
    if let Some(target_key) = TaskKey::parse(req) {
        let cfg = app.load_project()?;
        let alias = cfg.resolve_alias_key(&target_key);
        let is_transferred = || -> Result<bool, Box<dyn std::error::Error>> {
            Ok(app
                .list_transfers()?
                .records
                .iter()
                .any(|r| r.from_key == target_key || alias.as_ref() == Some(&r.from_key)))
        };
        if (project.backend == BackendKind::Remote && names.has_prefixes())
            || (!app.has_key(&target_key)?
                && (!cfg.has_prefix_ignore_case(&target_key.prefix)
                    || project.backend == BackendKind::Remote
                    || is_transferred()?))
        {
            let named_project =
                if explicit_flag && names.is_server_key(app, &target_key, keys.as_ref())? {
                    Some(project.id.as_str())
                } else {
                    None
                };
            return Ok(names.dependency_target(app, named_project, &target_key, add, keys)?);
        }
    }
    let target = if let Some(num_str) = lookup::parse_number(req)
        && let Ok(num) = num_str.parse::<u32>()
        && let target_key = lookup::key_for_number(app, names, num, keys)?
        && !app.has_key(&target_key)?
    {
        if project.backend == BackendKind::Remote {
            target_key
        } else {
            let cfg = app.load_project()?;
            let records = app.list_transfers()?.records;
            if let Some(matched) = cfg.all_prefixes().find_map(|prefix| {
                let candidate = TaskKey::new(prefix, num);
                records
                    .iter()
                    .any(|r| r.from_key == candidate)
                    .then_some(candidate)
            }) {
                matched
            } else {
                lookup::resolve_key(reg, app, names, raw, Titles::Match, keys)?
            }
        }
    } else {
        lookup::resolve_key(reg, app, names, raw, Titles::Match, keys)?
    };
    Ok(if add {
        app.dependency_target(&target)?
    } else {
        app.dependency_target_for_remove(&target)?
    })
}

fn format_broken_project_warning(id: &str, err: &dyn std::fmt::Display) -> String {
    let text = err.to_string();
    let prefix = format!("project `{id}`:");
    if text.starts_with(&prefix) {
        text
    } else {
        format!("{prefix} {text}")
    }
}

fn list_all_projects(
    reg: &Registry,
    options: &ListOptions,
    now: i64,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let today = today(now)?;
    list_filter_with_config(options, today, None)?;
    let mut groups = Vec::new();
    let mut warnings = Vec::new();
    let mut had_broken = false;
    let mut any_matched = false;
    let mut first_unmatched: Option<String> = None;
    let mut extra_hints: Vec<ProjectHierarchyHint> = Vec::new();
    let allow_offline = !options.unowned && !options.eligible;
    for project in &reg.projects {
        let mut stderr = Vec::new();
        let deadline = std::time::Instant::now() + cadet_registry::PROJECT_LOCK_WAIT_LIMIT;
        let mut announced = false;
        let shared = try_markdown_read_shared(
            reg,
            project,
            deadline,
            &mut announced,
            &mut stderr,
            |app, stderr| {
                list_project_reconciled(
                    project,
                    app,
                    &ReconcileReport::default(),
                    options,
                    today,
                    true,
                    false,
                    stderr,
                )
            },
        );
        let res = match shared {
            Ok(Some((tasks, trailing))) => {
                stderr.extend(trailing);
                Ok(tasks)
            }
            Err(err) => Err(err),
            Ok(None) => {
                let access = if project.backend == BackendKind::Markdown {
                    lock_project_until(reg, project, deadline, announced)
                        .map(|lock| ReadAccess::Locked(lock, false))
                        .map_err(Into::into)
                } else {
                    lock_for_read(
                        reg,
                        project,
                        project.backend == BackendKind::Remote && allow_offline,
                    )
                };
                match access {
                    Ok(ReadAccess::Locked(lock, has_cache)) => {
                        let res =
                            open_app_for_read(reg, project, &lock, has_cache, None, &mut stderr)
                                .and_then(|app| {
                                    let res = list_project(
                                        project,
                                        &app,
                                        options,
                                        today,
                                        now,
                                        true,
                                        &mut stderr,
                                    );
                                    collect_warnings(&app, &mut stderr);
                                    res
                                });
                        drop(lock);
                        res
                    }
                    Ok(ReadAccess::Cached { app }) => list_project_offline(
                        project,
                        &app,
                        options,
                        today,
                        true,
                        OfflineReason::BusyLock,
                        &mut stderr,
                    ),
                    Err(err) => Err(err),
                }
            }
        };
        output::write_stderr_lines(&stderr);
        match res {
            Ok(tasks) => {
                any_matched = true;
                groups.push((project.id.clone(), tasks));
            }
            Err(err) if err.is::<UnmatchedFilter>() => {
                first_unmatched.get_or_insert_with(|| format!("project `{}`: {err}", project.id));
                if let Ok(unmatched) = err.downcast::<UnmatchedFilter>()
                    && let Some(hint) = unmatched.hierarchy_hint
                {
                    extra_hints.push(hint);
                }
            }
            Err(err) => {
                had_broken = true;
                let msg = format_broken_project_warning(&project.id, &err);
                output::write_stderr_line(&format!("⚠ {}", escaped(&msg, "\n\t")));
                warnings.push(msg);
            }
        }
    }
    let mut had_incomplete_hierarchy = false;
    groups.extend(list_sources(
        reg,
        options,
        today,
        now,
        &mut warnings,
        &mut any_matched,
        &mut first_unmatched,
        &mut extra_hints,
        &mut had_incomplete_hierarchy,
    )?);
    let mut hints: Vec<ProjectHierarchyHint> = extra_hints;
    for (_, tasks) in &mut groups {
        match tasks.hierarchy_hint.take() {
            Some(hint) => hints.push(hint),
            None => had_incomplete_hierarchy = true,
        }
    }
    if !hints.is_empty()
        && let Ok(Some(index)) = reg.open_index_if_present()
    {
        let any_links = index.any_cached_parents().unwrap_or(true)
            || hints.iter().any(|h| {
                !h.meta.hidden_sub_task_uids.is_empty() || !h.meta.sub_task_projects.is_empty()
            });
        if any_links {
            let mut multi_inputs: Vec<cadet_app::MultiProjectInput> =
                Vec::with_capacity(hints.len());
            for hint in hints {
                match index
                    .cached_project_config(&hint.id)
                    .ok()
                    .flatten()
                    .and_then(|toml| ProjectConfig::parse(&toml).ok())
                    .zip(index.list_cached_tasks(&hint.id).ok())
                {
                    Some((cfg, tasks)) => multi_inputs.push(cadet_app::MultiProjectInput {
                        id: hint.id,
                        cfg,
                        tasks,
                        incomplete: hint.incomplete,
                        meta: hint.meta,
                    }),
                    None => had_incomplete_hierarchy = true,
                }
            }
            let extra_incomplete =
                had_broken || had_incomplete_hierarchy || reg.sources_error.is_some();
            let displayed_uids: std::collections::HashSet<&str> = groups
                .iter()
                .flat_map(|(_, tasks)| tasks.rows.iter().map(|r| r.uid.as_str()))
                .collect();
            let (all_counts, hier_warnings) =
                cadet_app::multi_project_counts(&multi_inputs, &displayed_uids, extra_incomplete);
            for (_, tasks) in &mut groups {
                for row in &tasks.rows {
                    if let Some(&c) = all_counts.get(&row.uid) {
                        tasks.sub_task_counts.insert(row.uid.clone(), c);
                    }
                }
            }
            for w in hier_warnings {
                output::write_stderr_line(&format!("⚠ {w}"));
                if !warnings.contains(&w) {
                    warnings.push(w);
                }
            }
        }
    }
    if !any_matched && let Some(unmatched) = first_unmatched {
        return Err(unmatched.into());
    }
    if json {
        let any_cached = groups.iter().any(|(_, tasks)| tasks.cached);
        let all_cached_have_as_of = groups
            .iter()
            .filter(|(_, tasks)| tasks.cached)
            .all(|(_, tasks)| tasks.as_of_ms.is_some());
        let as_of = if all_cached_have_as_of {
            groups
                .iter()
                .filter(|(_, tasks)| tasks.cached)
                .filter_map(|(_, tasks)| tasks.as_of_ms)
                .min()
                .and_then(rfc3339_ms)
        } else {
            None
        };
        for (project, tasks) in &groups {
            if tasks.cached {
                let notice = match tasks.as_of_ms.and_then(rfc3339_ms) {
                    Some(ts) => format!("`{project}`: cached data as of {ts}"),
                    None => format!("`{project}`: cached data from an earlier sync"),
                };
                warnings.push(notice);
            }
            warnings.extend(tasks.warnings.iter().cloned());
        }
        let tasks = groups
            .iter()
            .flat_map(|(project, tasks)| {
                let names = ProjectNames::new(reg, project);
                tasks.rows.iter().map(move |task| {
                    json::TaskSummaryOutput::from_summary(
                        &names,
                        task,
                        tasks
                            .dependencies
                            .get(&task.uid)
                            .map(Vec::as_slice)
                            .unwrap_or_default(),
                        tasks.sub_task_counts.get(&task.uid).copied(),
                    )
                })
            })
            .collect();
        let out = serde_json::to_string(
            &json::ListOutput::new(tasks).with_meta(any_cached, as_of, warnings),
        )?;
        output::write_stdout_line(&out).map_err(|e| output::stdout_write_error(e, None))?;
    } else {
        let mut out = String::new();
        let mut printed = false;
        for (project, tasks) in groups
            .into_iter()
            .filter(|(_, tasks)| !tasks.rows.is_empty())
        {
            if printed {
                out.push('\n');
            }
            let names = ProjectNames::new(reg, &project);
            let project_label = terminal_safe(&project);
            if let Some(name) = names.name() {
                output::push_line(
                    &mut out,
                    format_args!("{project_label} ({}):", terminal_safe(name)),
                );
            } else {
                output::push_line(&mut out, format_args!("{project_label}:"));
            }
            push_task_rows(&mut out, &names, &tasks);
            printed = true;
        }
        if !printed && !had_broken {
            output::push_line(&mut out, format_args!("no tasks"));
        }
        output::write_stdout(&out).map_err(|e| output::stdout_write_error(e, None))?;
    }
    if had_broken {
        return Err(SilentFailure.into());
    }
    Ok(())
}

/// Shared by `apply_assignment`'s undeclared-field branch and `ls --field`,
/// so the two ways of naming an undeclared field never drift into two
/// different error messages.
fn unknown_field_error(name: &str, config_path: &str) -> String {
    if name == "depends_on" {
        return "`depends_on` is reserved for prerequisites; use cadet depends add/remove".into();
    }
    if name == "parent" {
        return "`parent` is reserved for sub-tasks; use `cadet add --parent` or `cadet parent set/remove`".into();
    }
    format!("unknown field `{name}` — declare it in {config_path} under [[fields]]")
}

/// `ls --field` on a reserved name would otherwise fall through to
/// `cfg.fields` and print "declare it in project.toml under [[fields]]" —
/// advice that, followed literally, corrupts the config (a `[[fields]]`
/// entry whose name shadows a reserved one fails to parse) and then bricks
/// every command against the project until the edit is undone. Point at
/// the flag that already covers the reserved name instead of advising a
/// declaration that can never succeed.
fn reserved_field_redirect(name: &str) -> Option<&'static str> {
    match name {
        "tags" => Some("`tags` is not filterable via --field — use --tag instead"),
        "due" => Some("`due` is not filterable via --field — use --due-before/--due-after instead"),
        "state" => Some("`state` is not filterable via --field — use --state instead"),
        "priority" => Some("`priority` is not filterable via --field — use --priority instead"),
        "title" => Some("`title` has no ls filter"),
        "body" => Some("`body` has no ls filter"),
        "depends_on" => {
            Some("`depends_on` is reserved for prerequisites; use --eligible to filter waits")
        }
        "parent" => Some("`parent` is not filterable via --field — use `cadet tree` instead"),
        _ => None,
    }
}

/// The `name` half of a `name=value` pair, split out on its own so a
/// repeated name can be detected before any of a batch is applied.
fn assignment_name(pair: &str) -> Result<String, String> {
    let (name, _) = pair
        .split_once('=')
        .ok_or_else(|| format!("expected name=value, got `{pair}`"))?;
    Ok(name.trim().to_string())
}

/// `set K priority=low priority=high` silently taking the last one, and
/// `ls --field x=1 --field x=2` silently building a filter that can never
/// match, are both easier to get right by rejecting the repeat up front
/// than by documenting last-wins.
fn reject_duplicate_names(pairs: &[String]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for pair in pairs {
        let name = assignment_name(pair)?;
        if !seen.insert(name.clone()) {
            return Err(format!("`{name}` given more than once"));
        }
    }
    Ok(())
}

/// The same rule as `reject_duplicate_names`, one level out. `--priority
/// high --set priority=low` silently yielded `low`, and `--tag home --set
/// tags=work` silently yielded `[work]` — last-wins across two spellings of
/// one field, with no word to the user. `given` pairs each reserved name
/// with how the dedicated flag is spelled and whether it was actually
/// passed.
fn reject_flag_collisions(set: &[String], given: &[(&str, &str, bool)]) -> Result<(), String> {
    for pair in set {
        let name = assignment_name(pair)?;
        if let Some((n, flag, _)) = given
            .iter()
            .find(|(n, _, was_given)| *was_given && *n == name)
        {
            return Err(format!(
                "`{n}` given twice — as {flag} and as `--set {n}=…`; use one or the other"
            ));
        }
    }
    Ok(())
}

/// `cadet_core::parse_assignment` plus the CLI's error enrichment — the
/// core error can't know which `project.toml` to name. Used by both
/// `apply_assignment`'s undeclared-field branch and `ls --field`, so there
/// is exactly one place that resolves a name against `cfg.fields` and
/// parses its value, not three.
fn declared_assignment(
    cfg: &ProjectConfig,
    pair: &str,
    config_path: &str,
) -> Result<(String, cadet_core::FieldValue), String> {
    cadet_core::parse_assignment(cfg, pair).map_err(|e| match e {
        cadet_core::CoreError::UnknownField(name) => unknown_field_error(&name, config_path),
        other => other.to_string(),
    })
}

/// A bound that is not a date produces a silent, asymmetric wrong answer
/// from `TaskFilter` (a plain string comparison), not an error — `'2' <
/// 'b'` in ASCII means `--due-before banana` matches nearly everything and
/// `--due-after banana` matches nothing. Reject it up front instead, naming
/// the flag.
fn check_date_bound(flag: &str, raw: &str) -> Result<String, String> {
    cadet_core::canonical_due_date(raw)
        .map_err(|_| format!("`--{flag} {raw}` is not a date — expected a date such as 2026-08-10"))
}

pub(crate) fn trim_blank_lines(raw: &str) -> &str {
    let mut rest = raw;
    while let Some(nl) = rest.find('\n') {
        if rest[..nl].trim().is_empty() {
            rest = &rest[nl + 1..];
        } else {
            break;
        }
    }
    loop {
        let (head, tail) = match rest.rfind('\n') {
            Some(nl) => (&rest[..nl], &rest[nl + 1..]),
            None => ("", rest),
        };
        if tail.trim().is_empty() {
            rest = head;
            if rest.is_empty() {
                return "";
            }
        } else {
            return rest.strip_suffix('\r').unwrap_or(rest);
        }
    }
}

/// Turns `name=value` into a change. Reserved names are handled directly;
/// everything else must be declared in project.toml, and the error says so.
/// Shared by `add --set` and `set` — the single most common defect in this
/// codebase's history is two copies of this rule drifting apart.
fn apply_assignment(
    cfg: &ProjectConfig,
    changes: &mut TaskChanges,
    pair: &str,
    config_path: &str,
    mode: AssignmentMode,
    exact_body: bool,
) -> Result<(), String> {
    let (name, raw) = pair
        .split_once('=')
        .ok_or_else(|| format!("expected name=value, got `{pair}`"))?;
    let name = name.trim();
    if name == "body" {
        changes.body = Some(if exact_body {
            raw.to_string()
        } else {
            let body = trim_blank_lines(raw);
            if body.is_empty() {
                String::new()
            } else {
                format!("\n{body}\n")
            }
        });
        return Ok(());
    }
    let raw = raw.trim();
    match name {
        "title" => {
            check_title(raw)?;
            changes.title = Some(raw.to_string());
        }
        "state" => changes.state = Some(raw.to_string()),
        "priority" => changes.priority = Some(parse_priority_for(raw, &cfg.priorities)?),
        "due" => {
            if raw.is_empty() {
                changes.due = Some(None);
            } else {
                let due = match mode {
                    AssignmentMode::NewTask => {
                        cadet_core::reject_newlines("due", raw).map_err(|e| e.to_string())?;
                        raw.to_string()
                    }
                    AssignmentMode::ExistingTask { today } => {
                        cadet_core::resolve_due(raw, today).map_err(|e| e.to_string())?
                    }
                };
                changes.due = Some(Some(due));
            }
        }
        "tags" => {
            let mut tags = Vec::new();
            for tag in raw
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
            changes.tags = Some(tags);
        }
        other => {
            if raw.is_empty() {
                // A declaration check, not a no-op: the backend never put an
                // undeclared key into `task.fields` (see `App::update`), so
                // falling through without checking here would let this
                // "clear" request reach `update` and lose the CLI's
                // enriched "declare it in project.toml" message in favour
                // of the bare core one.
                if !cfg.fields.iter().any(|f| f.name == other) {
                    return Err(unknown_field_error(other, config_path));
                }
                changes.fields.insert(other.to_string(), None);
            } else {
                let (name, v) = declared_assignment(cfg, pair, config_path)?;
                changes.fields.insert(name, Some(v));
            }
        }
    }
    Ok(())
}

// Where tags are a provider's labels, a name can hold what a comma-separated list cannot.
fn check_tag_list(raw: &str, current: &[String]) -> Result<(), String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(());
    }
    if raw.split(',').all(|name| name.trim().is_empty()) {
        return Err(format!(
            "`tags={raw}` names no tag — use `tags=` to remove all tags"
        ));
    }
    match current
        .iter()
        .find(|tag| parse_tag(tag).ok().as_ref() != Some(*tag))
    {
        Some(tag) => Err(format!(
            "this task has the tag {tag:?}, which a comma-separated list cannot name, so a new \
             list would lose it — nothing was changed. Use `tags=` to remove all tags, or edit \
             them in cadet-desktop"
        )),
        None => Ok(()),
    }
}

struct CommandOutput {
    stdout: String,
    post_stderr: Vec<String>,
    saved_notice: Option<&'static str>,
    error: Option<Box<dyn std::error::Error>>,
}

enum LockedOutcome {
    Done(CommandOutput),
    List {
        tasks: Box<ListedTasks>,
        json: bool,
    },
    Show(Box<ShowPayload>),
    Tree(Box<TreePayload>),
    ShowTransferred {
        resolved: cadet_app::ResolvedTransfer,
        json: bool,
    },
    Edit {
        key: TaskKey,
        original: cadet_core::TaskText,
        draft: Draft,
    },
    UndoPrompt {
        next: cadet_app::UndoneChange,
        force: bool,
    },
    DonePrompt {
        targets: Vec<(TaskKey, TaskUid)>,
        states: Vec<String>,
        force: bool,
        json: bool,
    },
}

enum LockedResult<T> {
    Ok {
        value: T,
        pre_stderr: Vec<String>,
        trailing_warnings: Vec<String>,
    },
    Err {
        error: Box<dyn std::error::Error>,
        stderr: Vec<String>,
    },
}

fn with_locked_app<T>(
    reg: &Registry,
    project: &Project,
    lock: std::fs::File,
    has_cache: bool,
    prepared_remote: Option<Box<dyn SourceBackend>>,
    f: impl FnOnce(&App, &mut Vec<String>) -> Result<T, Box<dyn std::error::Error>>,
) -> LockedResult<T> {
    let mut pre_stderr = Vec::new();
    let app = match open_app_for_read(
        reg,
        project,
        &lock,
        has_cache,
        prepared_remote,
        &mut pre_stderr,
    ) {
        Ok(app) => app,
        Err(error) => {
            drop(lock);
            return LockedResult::Err {
                error,
                stderr: pre_stderr,
            };
        }
    };
    let res = f(&app, &mut pre_stderr);
    let mut trailing_warnings = Vec::new();
    collect_warnings(&app, &mut trailing_warnings);
    drop(app);
    drop(lock);
    match res {
        Ok(value) => LockedResult::Ok {
            value,
            pre_stderr,
            trailing_warnings,
        },
        Err(error) => {
            pre_stderr.extend(trailing_warnings);
            LockedResult::Err {
                error,
                stderr: pre_stderr,
            }
        }
    }
}

fn missing_tasks_json(tasks: &[cadet_app::MissingTask]) -> Vec<serde_json::Value> {
    tasks
        .iter()
        .map(|m| {
            serde_json::json!({
                "uid": m.uid.as_str(),
                "key": m.key.to_string(),
                "title": m.title,
                "path": m.path,
            })
        })
        .collect()
}

fn run_accept_missing(
    reg: &Registry,
    project: &Project,
    count: Option<usize>,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{IsTerminal, Write};

    if project.backend == BackendKind::LocalDb {
        return Err(
            "this backend has no task files to accept — it tracks deletions directly".into(),
        );
    }
    if let Some(path) = &project.path
        && !path.is_dir()
    {
        return Err(format!(
            "project folder `{}` is missing — restore the folder instead of accepting missing files",
            path.display()
        )
        .into());
    }

    let inspection = {
        let lock = reg.lock_tasks(project, |_| {})?;
        let app = reg.open_local_app(project, &lock)?;
        app.inspect_missing()?
    };

    if inspection.missing.is_empty() {
        if json {
            let payload = serde_json::json!({
                "accepted": [],
                "count": 0,
                "undoable": false,
            });
            return output::write_stdout(&format!("{payload}\n"))
                .map_err(|e| output::stdout_write_error(e, None));
        }
        return output::write_stdout("no missing task files\n")
            .map_err(|e| output::stdout_write_error(e, None));
    }

    if let Some(n) = count
        && n != inspection.missing.len()
    {
        return Err(format!(
            "--count {n} does not match the {} missing task file(s) — run `cadet doctor accept-missing` to list them",
            inspection.missing.len()
        )
        .into());
    }

    if !json {
        let mut list_out = String::new();
        for m in &inspection.missing {
            output::push_line(
                &mut list_out,
                format_args!(
                    "{}  {}  ({})",
                    terminal_safe(&m.key.to_string()),
                    terminal_safe(&m.title),
                    terminal_safe(&m.path)
                ),
            );
        }
        if inspection.notes_without_uid > 0 {
            output::push_line(
                &mut list_out,
                format_args!(
                    "{} note(s) in the folder have no uid; they may be some of these tasks",
                    inspection.notes_without_uid
                ),
            );
        }
        output::push_line(
            &mut list_out,
            format_args!("cadet undo cannot take back this removal"),
        );
        output::write_stdout(&list_out).map_err(|e| output::stdout_write_error(e, None))?;
    }

    if count.is_none() {
        if !std::io::stdin().is_terminal() {
            if json {
                let payload = serde_json::json!({
                    "missing": missing_tasks_json(&inspection.missing),
                    "count": inspection.missing.len(),
                    "notes_without_uid": inspection.notes_without_uid,
                    "undoable": false,
                });
                output::write_stdout(&format!("{payload}\n"))
                    .map_err(|e| output::stdout_write_error(e, None))?;
            }
            return Err(format!(
                "refusing without a terminal — pass --count {} to confirm removing these {} missing task(s) (cadet undo cannot take this back)",
                inspection.missing.len(),
                inspection.missing.len()
            )
            .into());
        }
        let prompt = format!(
            "Accept removal of {} missing task(s)? [y/N] ",
            inspection.missing.len()
        );
        let _ = std::io::stderr().write_all(prompt.as_bytes());
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let answer = line.trim().to_ascii_lowercase();
        if answer != "y" && answer != "yes" {
            return output::write_stdout("cancelled; nothing was removed\n")
                .map_err(|e| output::stdout_write_error(e, None));
        }
    }

    let accepted_uids: std::collections::BTreeSet<TaskUid> =
        inspection.missing.iter().map(|m| m.uid.clone()).collect();
    let removed = {
        let lock = reg.lock_tasks(project, |_| {})?;
        let app = reg.open_local_app(project, &lock)?;
        app.accept_missing(&accepted_uids, jiff_now_ms())?
    };

    if json {
        let payload = serde_json::json!({
            "accepted": missing_tasks_json(&removed),
            "count": removed.len(),
            "notes_without_uid": inspection.notes_without_uid,
            "undoable": false,
        });
        return output::write_stdout(&format!("{payload}\n"))
            .map_err(|e| output::stdout_write_error(e, None));
    }
    output::write_stdout(&format!(
        "removed {} missing task(s) from the index (cadet undo cannot take this back)\n",
        removed.len()
    ))
    .map_err(|e| output::stdout_write_error(e, None))
}

fn run_undo_op(
    app: &App,
    op: &str,
    force: bool,
    now: i64,
) -> Result<CommandOutput, Box<dyn std::error::Error>> {
    let refused = |e| undo_refused(app, e);
    let undone = app.undo_change(Some(op), force).map_err(refused)?;
    // `undo` removes the files its operation created, which is not the
    // kind of transient absence the reconcile grace period exists to
    // protect against. Reconcile immediately, treating any
    // uid observed absent for the first time as deleted at once
    // rather than pending — but ONLY a fresh absence: a task that
    // was already mid pending-deletion for an unrelated reason keeps
    // its own grace period untouched. `clear_index` would wipe that
    // unrelated task's tracking wholesale, dropping it from `list()`
    // without ever formally deleting it.
    let refreshed = app.reconcile_after_undo(now);
    let mut post_stderr = Vec::new();
    post_stderr.push(format!("took back {}", undo_line(&undone)));
    match refreshed {
        Ok(report) if report.scan_rejected.is_some() || report.incomplete_scan => {
            collect_reconcile_warnings(&report, &mut post_stderr);
        }
        Ok(_) => {}
        Err(e) => post_stderr.push(format!(
            "⚠ the undo is done, but the task list could not be refreshed: {}",
            terminal_safe(&e.to_string())
        )),
    }
    collect_warnings(app, &mut post_stderr);
    Ok(CommandOutput {
        stdout: "reverted\n".to_string(),
        post_stderr,
        saved_notice: Some("the undo is done"),
        error: None,
    })
}

pub(crate) fn format_write_key(names: &ProjectNames, key: &TaskKey, foreign_write: bool) -> String {
    let key = terminal_safe(&names.client_key(key).to_string());
    if foreign_write {
        format!("{}/{key}", terminal_safe(&names.id))
    } else {
        key
    }
}

fn format_state_change(
    names: &ProjectNames,
    app: &App,
    report: cadet_app::StateChangeReport,
    json: bool,
    done: bool,
    foreign_write: bool,
) -> Result<CommandOutput, Box<dyn std::error::Error>> {
    let mut out = String::new();
    if json {
        output::push_line(
            &mut out,
            format_args!(
                "{}",
                serde_json::to_string(&json::StateChangeOutput::new(names, &report))?
            ),
        );
    } else {
        for task in &report.tasks {
            let key = format_write_key(names, &task.key, foreign_write);
            if done && task.state == "done" {
                output::push_line(&mut out, format_args!("{key} done"));
            } else {
                output::push_line(
                    &mut out,
                    format_args!("{key} -> {}", terminal_safe(&task.state)),
                );
            }
        }
        if let Some(unblocked) = &report.unblocked {
            for task in unblocked {
                let key = format_write_key(names, &task.key, foreign_write);
                output::push_line(
                    &mut out,
                    format_args!("unblocked {key}  {}", terminal_safe(&task.title)),
                );
            }
        }
        for parent in &report.completed_parents {
            let label = match &parent.project {
                Some(p) => format!(
                    "{}/{}",
                    terminal_safe(p),
                    terminal_safe(&names.client_key_in(p, &parent.key).to_string())
                ),
                None => format_write_key(names, &parent.key, foreign_write),
            };
            output::push_line(
                &mut out,
                format_args!(
                    "all sub-tasks of {label} are done (parent stays {})",
                    terminal_safe(&parent.state)
                ),
            );
        }
    }
    let mut post_stderr = Vec::new();
    collect_warnings(app, &mut post_stderr);
    Ok(CommandOutput {
        stdout: out,
        post_stderr,
        saved_notice: (!report.tasks.is_empty()).then_some("the change was saved"),
        error: report.error.map(Into::into),
    })
}

fn emit_command_output(
    out: CommandOutput,
    trailing_warnings: &[String],
    unchecked_warning: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Err(err) = output::write_stdout(&out.stdout) {
        output::write_stderr_lines(&out.post_stderr);
        output::write_stderr_lines(trailing_warnings);
        let stdout_err = output::stdout_write_error(err, out.saved_notice);
        if let Some(cmd_err) = out.error {
            output::write_stderr_line(&format!(
                "error: {}",
                escaped(&stdout_err.to_string(), "\n\t")
            ));
            return Err(cmd_err);
        }
        return Err(stdout_err);
    }
    output::write_stderr_lines(&out.post_stderr);
    output::write_stderr_lines(trailing_warnings);
    if out.error.is_none()
        && let Some(warning) = unchecked_warning
    {
        output::write_stderr_line(warning);
    }
    if let Some(err) = out.error {
        return Err(err);
    }
    Ok(())
}

fn multiple_terminal_script_error(
    project_id: &str,
    names: &ProjectNames,
    keys: &[TaskKey],
    states: &[String],
    force: bool,
    foreign_write: bool,
) -> String {
    let list = states
        .iter()
        .map(|s| terminal_safe(s))
        .collect::<Vec<_>>()
        .join(", ");
    let force_flag = if force { " --force" } else { "" };
    match keys {
        [only] => {
            let key = format_write_key(names, only, foreign_write);
            format!(
                "project `{}` has multiple terminal states ({list}) — run `cadet mv {key} <state>{force_flag}`",
                terminal_safe(project_id),
            )
        }
        _ => format!(
            "project `{}` has multiple terminal states ({list}) — run `cadet mv <key> <state>{force_flag}` for each task",
            terminal_safe(project_id),
        ),
    }
}

fn prompt_terminal_state(states: &[String]) -> std::io::Result<Option<String>> {
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut writer = std::io::stderr();
    prompt_terminal_state_with(&mut reader, &mut writer, states)
}

fn prompt_terminal_state_with<R: std::io::BufRead, W: std::io::Write>(
    reader: &mut R,
    writer: &mut W,
    states: &[String],
) -> std::io::Result<Option<String>> {
    writeln!(writer, "Choose a terminal state:")?;
    for (idx, state) in states.iter().enumerate() {
        writeln!(writer, "  {}) {}", idx + 1, terminal_safe(state))?;
    }
    let choices = states
        .iter()
        .map(|s| terminal_safe(s))
        .collect::<Vec<_>>()
        .join(", ");
    loop {
        match prompt::ask_cancelable_with(reader, writer, "state", None)? {
            prompt::PromptInput::Eof => {
                writeln!(writer)?;
                return Ok(None);
            }
            prompt::PromptInput::DefaultAccepted => {
                writeln!(writer, "  error: choose one of: {choices}")?;
            }
            prompt::PromptInput::Value(raw) => {
                if let Some(exact) = states.iter().find(|s| s.as_str() == raw) {
                    return Ok(Some(exact.clone()));
                }
                if let Ok(index) = raw.parse::<usize>()
                    && (1..=states.len()).contains(&index)
                {
                    return Ok(Some(states[index - 1].clone()));
                }
                writeln!(
                    writer,
                    "  error: unknown terminal state `{}` — choose one of: {choices}",
                    terminal_safe(&raw)
                )?;
            }
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let reg = Registry::load()?;
    run_parsed(cli, reg)
}

fn run_parsed(mut cli: Cli, reg: Registry) -> Result<(), Box<dyn std::error::Error>> {
    // Handled before a project is resolved, since none may exist yet.
    if let Some(Cmd::Project { cmd, project }) = &mut cli.cmd {
        // Noted, never fatal. `--project` is global, and clap propagates the
        // ROOT spelling's value into this field too — so refusing here breaks
        // `cadet --project work project ls`, which is what anyone with
        // `alias c='cadet --project work'` types every time. A global flag that
        // does not apply to one subcommand is conventionally ignored; saying
        // nothing at all is the wart that put it in `project add --help` in the
        // first place.
        if project.is_some() {
            output::write_stderr_line(
                "note: --project does not apply to `cadet project`; ignoring",
            );
        }
        let cmd = cmd.take().unwrap_or(project::ProjectCmd::Ls);
        return project::run(cmd, reg).map_err(Into::into);
    }

    if let Some(Cmd::Source { cmd, project }) = &mut cli.cmd {
        if project.is_some() {
            output::write_stderr_line("note: --project does not apply to `cadet source`; ignoring");
        }
        let cmd = cmd.take().unwrap_or(source::SourceCmd::Ls);
        return source::run(cmd, reg).map_err(Into::into);
    }

    let command = cli.cmd.unwrap_or(Cmd::Ls {
        all_projects: false,
        all: false,
        states: vec![],
        tags: vec![],
        priority: None,
        due: None,
        due_before: None,
        due_after: None,
        fields: vec![],
        unowned: false,
        eligible: false,
        json: false,
    });
    let command = match command {
        Cmd::Ls {
            all_projects: true,
            all,
            states,
            tags,
            priority,
            due,
            due_before,
            due_after,
            fields,
            unowned,
            eligible,
            json,
        } => {
            if cli.project.is_some() {
                use clap::CommandFactory;
                Cli::command()
                    .error(
                        clap::error::ErrorKind::ArgumentConflict,
                        "the argument '--project <PROJECT>' cannot be used with '--all-projects'",
                    )
                    .exit();
            }
            return list_all_projects(
                &reg,
                &ListOptions {
                    all,
                    states,
                    tags,
                    priority,
                    due,
                    due_before,
                    due_after,
                    fields,
                    unowned,
                    eligible,
                },
                jiff_now_ms(),
                json,
            );
        }
        Cmd::Tree {
            key: None,
            all,
            all_projects: true,
            json,
        } => {
            if cli.project.is_some() {
                use clap::CommandFactory;
                Cli::command()
                    .error(
                        clap::error::ErrorKind::ArgumentConflict,
                        "the argument '--project <PROJECT>' cannot be used with '--all-projects'",
                    )
                    .exit();
            }
            return tree_all_projects(&reg, all, jiff_now_ms(), json);
        }
        command => command,
    };

    // One resolver, shared with `cadet project which`, so the precedence
    // rule exists once. `--project` and `CADET_PROJECT` are one selector and
    // get one error: the env spelling used to fall through to "no default
    // project set", which is false whenever a default *is* set and sends the
    // user to fix the wrong thing.
    if matches!(command, Cmd::Transfer { .. })
        && let Some(raw_proj) = cli
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && reg.find(raw_proj).is_none()
        && let Some((src_name, _)) = reg.split_source_id(raw_proj)
    {
        return Err(lookup::remote_source_transfer_error(&reg, raw_proj, src_name).into());
    }

    let cwd = std::env::current_dir().ok();
    let selection = dirmatch::resolve_optional(&reg, cli.project.as_deref(), cwd.as_deref())?;
    let explicit_flag = selection
        .as_ref()
        .is_some_and(|sel| sel.source == dirmatch::Source::Flag);
    let current = match &selection {
        Some(sel) if sel.source == dirmatch::Source::Flag => {
            lookup::CurrentProject::ExplicitFlag(&sel.project)
        }
        Some(sel) => lookup::CurrentProject::Implicit(&sel.project),
        None => lookup::CurrentProject::None,
    };
    let resolved = resolve_command_project(&reg, command, current)?;
    let project = resolved.project;
    let foreign_write =
        selection.as_ref().map(|s| s.project.id.as_str()) != Some(project.id.as_str());
    let run_ctx = RunContext {
        explicit_flag,
        foreign_write,
        prefix_assumed_keys: resolved.prefix_assumed_keys,
        unreadable_projects: resolved.unreadable_projects.clone(),
        pre_warnings: resolved.pre_warnings,
    };
    run_in_project(&reg, project.clone(), resolved.command, run_ctx)
        .map_err(|err| explain(&reg, &project, err))
        .map_err(|err| {
            if explicit_flag && let Some(spec) = resolved.spec {
                lookup::annotate_explicit_project_missing_key(&reg, &project, spec, err)
            } else {
                lookup::annotate_missing_key(err, &resolved.unreadable_projects)
            }
        })
}

struct ResolvedCommand {
    project: Project,
    command: Cmd,
    spec: Option<lookup::CommandSpec>,
    unreadable_projects: Vec<String>,
    prefix_assumed_keys: Vec<TaskKey>,
    pre_warnings: Vec<String>,
}

struct RunContext {
    explicit_flag: bool,
    foreign_write: bool,
    prefix_assumed_keys: Vec<TaskKey>,
    unreadable_projects: Vec<String>,
    pre_warnings: Vec<String>,
}

fn check_fresh_remote_prefix(
    names: &ProjectNames,
    project: &Project,
    app: &App,
    prefix_assumed_keys: &[TaskKey],
) -> Result<(), Box<dyn std::error::Error>> {
    if project.backend != BackendKind::Remote
        || prefix_assumed_keys.is_empty()
        || names.prefix().is_some()
    {
        return Ok(());
    }
    let fresh_cfg = app.load_project()?;
    if let Some(key) = prefix_assumed_keys
        .iter()
        .find(|k| !fresh_cfg.has_prefix_ignore_case(&k.prefix))
    {
        return Err(format!(
            "project `{}` now uses key prefix `{}`, not `{}` — nothing was changed; pass `{}/{key}` to act on `{}` or run `cadet ls --all-projects` to refresh other projects",
            project.id, fresh_cfg.prefix, key.prefix, project.id, project.id
        )
        .into());
    }
    Ok(())
}

fn unchecked_projects_write_warning(
    foreign_write: bool,
    prefix_assumed_keys: &[TaskKey],
    unreadable_projects: &[String],
) -> Option<String> {
    if !foreign_write || prefix_assumed_keys.is_empty() || unreadable_projects.is_empty() {
        return None;
    }
    let mut prefixes: Vec<&str> = prefix_assumed_keys
        .iter()
        .map(|k| k.prefix.as_str())
        .collect();
    prefixes.sort_unstable();
    prefixes.dedup();
    let safe_unreadable: Vec<String> = unreadable_projects
        .iter()
        .map(|p| terminal_safe(p))
        .collect();
    Some(format!(
        "⚠ could not check project(s) for prefix `{}`: {}",
        prefixes.join("`, `"),
        safe_unreadable.join(", ")
    ))
}

fn resolve_command_project(
    reg: &Registry,
    mut command: Cmd,
    current: lookup::CurrentProject<'_>,
) -> Result<ResolvedCommand, Box<dyn std::error::Error>> {
    enum KeyTarget<'a> {
        Single(&'a mut String, lookup::CommandSpec),
        Many(&'a mut Vec<String>, lookup::CommandSpec),
        None,
    }
    let target = match &mut command {
        Cmd::Show { key, .. } => KeyTarget::Single(key, lookup::CommandSpec::read_only("show")),
        Cmd::Set { key, .. } => KeyTarget::Single(key, lookup::CommandSpec::new("set")),
        Cmd::Mv { key, .. } => KeyTarget::Single(key, lookup::CommandSpec::new("mv")),
        Cmd::Done { keys, .. } => KeyTarget::Many(keys, lookup::CommandSpec::new("done")),
        Cmd::Claim(args) => KeyTarget::Single(&mut args.key, lookup::CommandSpec::new("claim")),
        Cmd::Release(args) => KeyTarget::Single(&mut args.key, lookup::CommandSpec::new("release")),
        Cmd::Edit { key, .. } => KeyTarget::Single(key, lookup::CommandSpec::new("edit")),
        Cmd::Rm { keys } => KeyTarget::Many(keys, lookup::CommandSpec::new("rm")),
        Cmd::Depends {
            cmd: DependsCmd::Add { key, .. },
        } => KeyTarget::Single(key, lookup::CommandSpec::new("depends add")),
        Cmd::Depends {
            cmd: DependsCmd::Remove { key, .. },
        } => KeyTarget::Single(key, lookup::CommandSpec::new("depends remove")),
        Cmd::Parent {
            cmd: ParentCmd::Set { key, .. },
        } => KeyTarget::Single(key, lookup::CommandSpec::new("parent set")),
        Cmd::Parent {
            cmd: ParentCmd::Remove { key },
        } => KeyTarget::Single(key, lookup::CommandSpec::new("parent remove")),
        Cmd::Tree { key: Some(key), .. } => {
            KeyTarget::Single(key, lookup::CommandSpec::read_only("tree"))
        }
        Cmd::Transfer { keys, .. } => KeyTarget::Many(keys, lookup::CommandSpec::transfer()),
        _ => KeyTarget::None,
    };
    let (project, spec, unreadable_projects, prefix_assumed_keys, pre_warnings) = match target {
        KeyTarget::Single(key, spec) => {
            let resolved = lookup::resolve_project_for_key(reg, key, current, spec)?;
            *key = resolved.key;
            (
                resolved.project,
                Some(spec),
                resolved.unreadable_projects,
                resolved.prefix_assumed_keys,
                resolved.pre_warnings,
            )
        }
        KeyTarget::Many(keys, spec) => {
            let resolved = lookup::resolve_project_for_keys(reg, keys, current, spec)?;
            *keys = resolved.keys;
            (
                resolved.project,
                Some(spec),
                resolved.unreadable_projects,
                resolved.prefix_assumed_keys,
                resolved.pre_warnings,
            )
        }
        KeyTarget::None => match current {
            lookup::CurrentProject::ExplicitFlag(p) | lookup::CurrentProject::Implicit(p) => {
                (p.clone(), None, Vec::new(), Vec::new(), Vec::new())
            }
            lookup::CurrentProject::None => return Err(dirmatch::no_project_error(reg).into()),
        },
    };
    Ok(ResolvedCommand {
        project,
        command,
        spec,
        unreadable_projects,
        prefix_assumed_keys,
        pre_warnings,
    })
}

// Long enough to be unique among the changes of one project.
fn short_id(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

fn undo_line(change: &cadet_app::UndoneChange) -> String {
    format_undo_line(&change.id, change.at, &change.changes, &change.keys, None)
}

fn format_undo_line(
    id: &str,
    at: jiff::Timestamp,
    changes: &[String],
    keys: &[TaskKey],
    names: Option<&ProjectNames>,
) -> String {
    let at = at.to_zoned_datetime(jiff::tz::TimeZone::system());
    let keys: Vec<String> = keys
        .iter()
        .map(|k| match names {
            Some(names) => names.client_key(k).to_string(),
            None => k.to_string(),
        })
        .collect();
    let tasks = match keys.as_slice() {
        [] => String::new(),
        [one] => format!(" (task {one})"),
        many => format!(" (tasks {})", many.join(", ")),
    };
    terminal_safe(&format!(
        "{}, {}: {}{tasks}",
        short_id(id),
        at.strftime("%Y-%m-%d %H:%M:%S"),
        changes.join("; "),
    ))
}

fn remote_op_matches(op_id: &str, given: &str) -> bool {
    op_id == given || (given.len() >= 7 && op_id.starts_with(given))
}

const UNDO_EFFECT_MAX_VALUE: usize = 40;
const UNDO_EFFECT_MAX_TASKS: usize = 3;

fn join_undo_parts(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [one] => one.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

fn format_remote_undo_effect(task: &cadet_sources::RemoteUndoTask, names: &ProjectNames) -> String {
    let key = names.client_key(&task.key);
    let name = format!("{key} \"{}\"", task.title);
    let cadet_sources::RemoteUndoEffect::Changed { values, body } = &task.effect else {
        return match task.effect {
            cadet_sources::RemoteUndoEffect::Removed => format!("{name} is removed again"),
            _ => format!("{name} is back"),
        };
    };
    let title_changed_to_shown = values
        .iter()
        .any(|(field, value)| field == "title" && value == &task.title);
    let subject = if title_changed_to_shown {
        key.to_string()
    } else {
        name
    };
    let values = values.iter().map(|(field, value)| match value.as_str() {
        "" => format!("no {field}"),
        value if value.contains('\n') || value.chars().count() > UNDO_EFFECT_MAX_VALUE => {
            format!("its earlier {field}")
        }
        value => format!("{field} \"{value}\""),
    });
    let text = body.then(|| "its earlier text".to_string());
    let parts: Vec<String> = values.chain(text).collect();
    match parts.as_slice() {
        [] => format!("{subject} stays as it is"),
        parts => format!("{subject} has {} again", join_undo_parts(parts)),
    }
}

fn format_remote_undo_effects(
    tasks: &[cadet_sources::RemoteUndoTask],
    names: &ProjectNames,
) -> Option<String> {
    if tasks.is_empty() {
        return None;
    }
    let left = tasks.len().saturating_sub(UNDO_EFFECT_MAX_TASKS);
    let more = (left > 0).then(|| match left {
        1 => "1 more task goes back too".to_string(),
        left => format!("{left} more tasks go back too"),
    });
    let shown = tasks
        .iter()
        .take(UNDO_EFFECT_MAX_TASKS)
        .map(|task| format_remote_undo_effect(task, names));
    let combined: Vec<String> = shown.chain(more).collect();
    Some(terminal_safe(&combined.join(". ")))
}

fn run_remote_undo(
    reg: &Registry,
    project: &Project,
    names: &ProjectNames,
    op: Option<String>,
    force: bool,
    pre_warnings: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    output::write_stderr_lines(pre_warnings);
    if force {
        return Err(
            "remote undo does not support --force — intervening or unrecorded changes cannot be overridden remotely"
                .into(),
        );
    }
    let active_adapters = adapters();
    cadet_sources::require_remote_undo_capabilities_with_adapters(reg, project, &active_adapters)?;
    let remote = open_remote(reg, project)?;
    let preview = match remote.preview_remote_undo() {
        Ok(preview) => {
            print_remote_warnings(remote.as_ref());
            preview
        }
        Err(err) => {
            print_remote_warnings(remote.as_ref());
            return Err(project_error(project, err));
        }
    };
    cadet_sources::outbox::check_remote_undo_outbox(&reg.root, project, &preview.actor_id)?;
    let preview_line = format_undo_line(
        &preview.op_id,
        preview.at,
        &preview.changes,
        &preview.keys,
        Some(names),
    );
    match op {
        Some(given) => {
            if !remote_op_matches(&preview.op_id, &given) {
                return Err(format!(
                    "`{}` is not your last change; that is {} — nothing was changed",
                    terminal_safe(&given),
                    short_id(&preview.op_id)
                )
                .into());
            }
        }
        None => {
            output::write_stderr_line(&format!("your last change is {preview_line}"));
            if let Some(summary) = format_remote_undo_effects(&preview.tasks, names) {
                output::write_stderr_line(&format!("afterwards: {summary}."));
            }
            if !prompt::is_interactive() {
                return Err(format!(
                    "nothing was changed — `cadet undo --op {}` takes it back",
                    short_id(&preview.op_id)
                )
                .into());
            }
            if !prompt::confirm("take it back?")? {
                return Err("nothing was changed".into());
            }
        }
    }
    cadet_sources::outbox::check_remote_undo_outbox(&reg.root, project, &preview.actor_id)?;
    let outcome = match remote.execute_remote_undo(&preview) {
        Ok(outcome) => {
            print_remote_warnings(remote.as_ref());
            outcome
        }
        Err(err) => {
            print_remote_warnings(remote.as_ref());
            return Err(project_error(project, err));
        }
    };
    let done_line = format_undo_line(
        &outcome.op_id,
        outcome.at,
        &outcome.changes,
        &outcome.keys,
        Some(names),
    );
    let mut post_stderr = Vec::new();
    if outcome.confirmed_after_lost_reply {
        post_stderr.push(format!(
            "took back {done_line} (confirmed after lost reply)"
        ));
    } else {
        post_stderr.push(format!("took back {done_line}"));
    }
    if let Some(summary) = format_remote_undo_effects(&outcome.tasks, names) {
        post_stderr.push(format!("{summary}."));
    }

    let refresh_err =
        match lock_project(reg, project) {
            Ok(lock) => {
                let now = jiff_now_ms();
                match with_locked_app(reg, project, lock, false, Some(remote), |app, stderr| {
                    match app.reconcile_after_undo(now) {
                        Ok(report) => {
                            collect_reconcile_warnings(&report, stderr);
                            Ok(())
                        }
                        Err(err) => Err(reconcile_error(project, err)),
                    }
                }) {
                    LockedResult::Ok {
                        pre_stderr,
                        trailing_warnings,
                        ..
                    } => {
                        post_stderr.extend(pre_stderr);
                        post_stderr.extend(trailing_warnings);
                        None
                    }
                    LockedResult::Err { error, stderr } => {
                        post_stderr.extend(stderr);
                        Some(error.to_string())
                    }
                }
            }
            Err(err) => Some(err.to_string()),
        };
    if let Some(reason) = refresh_err {
        post_stderr.push(format!(
            "⚠ the undo is done, but the task list could not be refreshed: {}",
            terminal_safe(&reason)
        ));
    }
    if let Err(err) = output::write_stdout("reverted\n") {
        output::write_stderr_lines(&post_stderr);
        return Err(output::stdout_write_error(err, Some("the undo is done")));
    }
    output::write_stderr_lines(&post_stderr);
    Ok(())
}

// Every refusal that `--force` lifts names the command that does so and what it would take back.
fn undo_refused(app: &App, error: AppError) -> Box<dyn std::error::Error> {
    if let AppError::Git(cadet_app::GitError::NotLast { last, given }) = error {
        return AppError::Git(cadet_app::GitError::NotLast {
            last: short_id(&last).to_owned(),
            given,
        })
        .into();
    }
    if !error.yields_to_force() {
        return error.into();
    }
    let error = terminal_safe(&error.to_string());
    match app.next_undo(true) {
        Ok(next) => format!(
            "{error}. `cadet undo --op {} --force` takes back {} all the same",
            short_id(&next.id),
            undo_line(&next)
        ),
        Err(e) => format!("{error}. No earlier change can be taken back either: {e}"),
    }
    .into()
}

fn required_write_capabilities(command: &Cmd) -> Vec<Capability> {
    match command {
        Cmd::Add { parent, .. } => {
            let mut caps = vec![Capability::Create];
            if parent.is_some() {
                caps.push(Capability::ChangeParent);
            }
            caps
        }
        Cmd::Set { assignments, .. } => {
            let names = assignments
                .iter()
                .map(|item| item.split_once('=').map_or("", |(name, _)| name.trim()));
            let state = names
                .clone()
                .any(|name| name == "state")
                .then_some(Capability::ChangeState);
            let edit = cadet_app::edit_capability_for(names)
                .or_else(|| state.is_none().then_some(Capability::Edit));
            state.into_iter().chain(edit).collect()
        }
        Cmd::Done { .. } | Cmd::Mv { .. } => vec![Capability::ChangeState],
        Cmd::Rm { .. } => vec![Capability::Delete],
        Cmd::Claim { .. } | Cmd::Release { .. } => {
            vec![Capability::Claim, Capability::ChangeState]
        }
        Cmd::Parent { .. } => vec![Capability::ChangeParent],
        Cmd::Depends { .. } => vec![Capability::ChangeDependencies],
        Cmd::Edit {
            body_file: Some(_), ..
        } => vec![Capability::EditDescription],
        Cmd::Edit {
            append_body_file: Some(_),
            ..
        } => vec![Capability::Edit],
        Cmd::Edit { .. } => vec![Capability::EditRawText],
        Cmd::Transfer { dry_run: false, .. } => vec![Capability::TransferOut],
        Cmd::Doctor {
            cmd: Some(DoctorCmd::RepairState { .. }),
        } => vec![Capability::ChangeState],
        _ => Vec::new(),
    }
}

fn run_in_project(
    reg: &Registry,
    project: Project,
    command: Cmd,
    ctx: RunContext,
) -> Result<(), Box<dyn std::error::Error>> {
    let RunContext {
        explicit_flag,
        foreign_write,
        prefix_assumed_keys,
        unreadable_projects,
        pre_warnings,
    } = ctx;
    let active_adapters = adapters();
    for cap in required_write_capabilities(&command) {
        cadet_sources::require_project_capability_with_adapters(
            reg,
            &project,
            cap,
            &active_adapters,
        )?;
    }
    let names = &ProjectNames::new(reg, &project.id);
    let started_at = jiff_now_ms();
    enum Prepared {
        Add {
            draft: cadet_app::TaskDraft,
            parent: Option<String>,
        },
        AddError(Box<dyn std::error::Error>),
        EditBody {
            key: String,
            raw: String,
            expected: Option<Revision>,
            append: bool,
        },
        Other(Cmd),
    }
    let mut prepared_remote: Option<Box<dyn SourceBackend>> = None;
    let prepared = match command {
        Cmd::Add {
            title,
            interactive,
            literal,
            due,
            no_due,
            tags,
            priority,
            state,
            parent,
            set,
            body_file,
        } => {
            let parent_arg = parent.clone();
            let options = add::Options {
                title,
                interactive,
                literal,
                due,
                no_due,
                tags,
                priority,
                state,
                parent,
                set,
                body_file,
            };
            if project.backend == BackendKind::Remote {
                prepared_remote = Some(open_remote(reg, &project)?);
            }
            match add::prepare(
                options,
                reg,
                &project,
                prepared_remote.as_deref(),
                today(started_at)?,
            ) {
                Ok(Some(draft)) => Prepared::Add {
                    draft,
                    parent: parent_arg,
                },
                Ok(None) => return Ok(()),
                Err(error) if project.backend == BackendKind::Remote => return Err(error),
                Err(error) => Prepared::AddError(error),
            }
        }
        command => Prepared::Other(command),
    };

    if project.backend == BackendKind::Remote {
        match &prepared {
            Prepared::Other(Cmd::Adopt) => {
                return Err(
                    "this backend does not support adopt — a remote project has no loose notes to adopt; every task is already written with a uid"
                        .into(),
                );
            }
            Prepared::Other(Cmd::Edit {
                body_file: None,
                append_body_file: None,
                ..
            }) => {
                return Err(
                    "this backend does not support editing in $EDITOR. Use `cadet edit <KEY> --body-file <path>`, `cadet edit <KEY> --append-body-file <path>` or `cadet set`"
                        .into(),
                );
            }
            Prepared::Other(Cmd::Undo { op, force }) => {
                return run_remote_undo(reg, &project, names, op.clone(), *force, &pre_warnings);
            }
            Prepared::Other(Cmd::Doctor {
                cmd: Some(DoctorCmd::AcceptMissing { .. }),
            }) => {
                return Err(
                    "cannot accept missing files on a remote project — run `cadet doctor accept-missing` on the machine that holds the files"
                        .into(),
                );
            }
            _ => {}
        }
    }

    if let Prepared::Other(Cmd::Transfer {
        keys,
        to,
        dry_run,
        state,
        priority,
        drop_fields,
        with_sub_tasks,
        cancel,
        leave_copy,
        json,
    }) = prepared
    {
        let unchecked_warning = (!dry_run)
            .then(|| {
                unchecked_projects_write_warning(
                    foreign_write,
                    &prefix_assumed_keys,
                    &unreadable_projects,
                )
            })
            .flatten();
        output::write_stderr_lines(&pre_warnings);
        transfer::run(
            reg,
            &project,
            transfer::TransferArgs {
                keys,
                to,
                dry_run,
                state,
                priority,
                drop_fields,
                with_sub_tasks,
                cancel,
                leave_copy,
                json,
                foreign_write,
            },
        )?;
        if let Some(warning) = unchecked_warning {
            output::write_stderr_line(&warning);
        }
        return Ok(());
    }

    if let Prepared::Other(Cmd::Doctor {
        cmd: Some(DoctorCmd::AcceptMissing { count, json }),
    }) = prepared
    {
        return run_accept_missing(reg, &project, count, json);
    }

    let prepared = match prepared {
        Prepared::Other(Cmd::Edit {
            key,
            body_file: Some(path),
            if_revision,
            ..
        }) => {
            let raw = read_body_file(&path, "--body-file")?;
            if raw.trim().is_empty() {
                let display_key = if foreign_write {
                    format!(
                        "{}/{}",
                        terminal_safe(&project.id),
                        terminal_safe(key.trim())
                    )
                } else {
                    key.clone()
                };
                let clear_hint = match project.backend {
                    BackendKind::Markdown => format!("cadet edit {display_key}"),
                    BackendKind::LocalDb | BackendKind::Remote => {
                        format!("cadet set {display_key} body=")
                    }
                };
                return Err(format!(
                    "refusing empty description for `{display_key}` — run `{clear_hint}` to clear the description"
                )
                .into());
            }
            Prepared::EditBody {
                key,
                raw,
                expected: if_revision.map(Revision::from_raw),
                append: false,
            }
        }
        Prepared::Other(Cmd::Edit {
            key,
            append_body_file: Some(path),
            ..
        }) => {
            let raw = read_body_file(&path, "--append-body-file")?;
            if raw.trim().is_empty() {
                return Err("refusing empty note for `--append-body-file`".into());
            }
            Prepared::EditBody {
                key,
                raw,
                expected: None,
                append: true,
            }
        }
        other => other,
    };

    let allow_offline_read = project.backend == BackendKind::Remote
        && matches!(
            &prepared,
            Prepared::Other(
                Cmd::Ls {
                    unowned: false,
                    eligible: false,
                    ..
                } | Cmd::Show { .. }
                    | Cmd::Tree { .. }
            )
        );
    let is_read_only_cmd = matches!(
        &prepared,
        Prepared::Other(Cmd::Show { .. } | Cmd::Ls { .. } | Cmd::Tree { .. })
    );
    let now = jiff_now_ms();
    let deadline = std::time::Instant::now() + cadet_registry::PROJECT_LOCK_WAIT_LIMIT;
    let mut announced = false;
    if is_read_only_cmd && project.backend == BackendKind::Markdown {
        let mut stderr = pre_warnings.clone();
        let shared_res = try_markdown_read_shared(
            reg,
            &project,
            deadline,
            &mut announced,
            &mut stderr,
            |app, stderr| match &prepared {
                Prepared::Other(Cmd::Ls {
                    all_projects: _,
                    all,
                    states,
                    tags,
                    priority,
                    due,
                    due_before,
                    due_after,
                    fields,
                    unowned,
                    eligible,
                    json,
                }) => {
                    let options = ListOptions {
                        all: *all,
                        states: states.clone(),
                        tags: tags.clone(),
                        priority: priority.clone(),
                        due: *due,
                        due_before: due_before.clone(),
                        due_after: due_after.clone(),
                        fields: fields.clone(),
                        unowned: *unowned,
                        eligible: *eligible,
                    };
                    let tasks = list_project_reconciled(
                        &project,
                        app,
                        &ReconcileReport::default(),
                        &options,
                        today(now)?,
                        false,
                        false,
                        stderr,
                    )?;
                    Ok(LockedOutcome::List {
                        tasks: Box::new(tasks),
                        json: *json,
                    })
                }
                Prepared::Other(Cmd::Show { key, json }) => match show_task_reconciled(
                    names,
                    &project,
                    app,
                    &ReconcileReport::default(),
                    ShowRequest {
                        raw_key: key,
                        prefix_assumed_keys: &prefix_assumed_keys,
                        now,
                        json: *json,
                    },
                    false,
                    stderr,
                )? {
                    ShowOutcome::Ready(payload) => Ok(LockedOutcome::Show(payload)),
                    ShowOutcome::Transferred(resolved) => Ok(LockedOutcome::ShowTransferred {
                        resolved,
                        json: *json,
                    }),
                },
                Prepared::Other(Cmd::Tree {
                    key,
                    all,
                    all_projects,
                    json,
                }) => {
                    let payload = tree_task_reconciled(
                        reg,
                        names,
                        &project,
                        app,
                        &ReconcileReport::default(),
                        key.as_deref(),
                        *all,
                        *all_projects,
                        &prefix_assumed_keys,
                        *json,
                        false,
                        stderr,
                    )?;
                    Ok(LockedOutcome::Tree(Box::new(payload)))
                }
                _ => unreachable!("is_read_only_cmd only matches Ls, Show, and Tree"),
            },
        );
        match shared_res {
            Ok(Some((outcome, trailing_warnings))) => {
                output::write_stderr_lines(&stderr);
                match outcome {
                    LockedOutcome::List { tasks, json } => {
                        let stdout = format_list(names, &tasks, json)?;
                        let res = output::write_stdout(&stdout)
                            .map_err(|e| output::stdout_write_error(e, None));
                        output::write_stderr_lines(&trailing_warnings);
                        return res;
                    }
                    LockedOutcome::Show(payload) => {
                        let stdout = payload.render(names)?;
                        let res = output::write_stdout(&stdout)
                            .map_err(|e| output::stdout_write_error(e, None));
                        output::write_stderr_lines(&trailing_warnings);
                        return res;
                    }
                    LockedOutcome::Tree(payload) => {
                        let stdout = payload.render(names, &project.id)?;
                        let res = output::write_stdout(&stdout)
                            .map_err(|e| output::stdout_write_error(e, None));
                        output::write_stderr_lines(&trailing_warnings);
                        return res;
                    }
                    LockedOutcome::ShowTransferred { resolved, json } => {
                        output::write_stderr_lines(&trailing_warnings);
                        return render_transferred_show(reg, resolved, json, now);
                    }
                    _ => unreachable!("shared read only produces read outcomes"),
                }
            }
            Err(err) => {
                output::write_stderr_lines(&stderr);
                return Err(err);
            }
            Ok(None) => {}
        }
    }

    let (lock, has_cache) = if is_read_only_cmd && project.backend == BackendKind::Markdown {
        (
            lock_project_until(reg, &project, deadline, announced)?,
            false,
        )
    } else {
        match lock_for_read(reg, &project, allow_offline_read)? {
            ReadAccess::Locked(lock, has_cache) => (lock, has_cache),
            ReadAccess::Cached { app } => {
                let mut stderr = pre_warnings;
                let result: Result<String, Box<dyn std::error::Error>> = match prepared {
                    Prepared::Other(Cmd::Ls {
                        all_projects: _,
                        all,
                        states,
                        tags,
                        priority,
                        due,
                        due_before,
                        due_after,
                        fields,
                        unowned,
                        eligible,
                        json,
                    }) => {
                        let options = ListOptions {
                            all,
                            states,
                            tags,
                            priority,
                            due,
                            due_before,
                            due_after,
                            fields,
                            unowned,
                            eligible,
                        };
                        (|| -> Result<String, Box<dyn std::error::Error>> {
                            let tasks = list_project_offline(
                                &project,
                                &app,
                                &options,
                                today(now)?,
                                false,
                                OfflineReason::BusyLock,
                                &mut stderr,
                            )?;
                            format_list(names, &tasks, json)
                        })()
                    }
                    Prepared::Other(Cmd::Show { key, json }) => show_task_cached(
                        names,
                        &project,
                        &app,
                        &key,
                        json,
                        OfflineReason::BusyLock,
                        &mut stderr,
                    ),
                    Prepared::Other(Cmd::Tree {
                        key,
                        all,
                        all_projects,
                        json,
                    }) => tree_task_cached(
                        names,
                        &project,
                        &app,
                        key.as_deref(),
                        all,
                        all_projects,
                        json,
                        OfflineReason::BusyLock,
                        &mut stderr,
                    ),
                    _ => unreachable!("allow_offline_read only matches Ls, Show, and Tree"),
                };
                output::write_stderr_lines(&stderr);
                let stdout = result?;
                return output::write_stdout(&stdout)
                    .map_err(|e| output::stdout_write_error(e, None));
            }
        }
    };

    let project_ref = &project;
    let unchecked_warning = (!is_read_only_cmd)
        .then(|| {
            unchecked_projects_write_warning(
                foreign_write,
                &prefix_assumed_keys,
                &unreadable_projects,
            )
        })
        .flatten();
    let outcome = with_locked_app(
        reg,
        project_ref,
        lock,
        has_cache,
        prepared_remote,
        move |app, stderr| {
            let project = project_ref;
            stderr.extend(pre_warnings);
            match prepared {
                Prepared::Other(Cmd::Ls {
                    all_projects: _,
                    all,
                    states,
                    tags,
                    priority,
                    due,
                    due_before,
                    due_after,
                    fields,
                    unowned,
                    eligible,
                    json,
                }) => {
                    let options = ListOptions {
                        all,
                        states,
                        tags,
                        priority,
                        due,
                        due_before,
                        due_after,
                        fields,
                        unowned,
                        eligible,
                    };
                    let tasks =
                        list_project(project, app, &options, today(now)?, now, false, stderr)?;
                    return Ok(LockedOutcome::List {
                        tasks: Box::new(tasks),
                        json,
                    });
                }
                Prepared::Other(Cmd::Show { key, json }) => {
                    match show_task(
                        names,
                        project,
                        app,
                        ShowRequest {
                            raw_key: &key,
                            prefix_assumed_keys: &prefix_assumed_keys,
                            now,
                            json,
                        },
                        stderr,
                    )? {
                        ShowOutcome::Ready(payload) => {
                            return Ok(LockedOutcome::Show(payload));
                        }
                        ShowOutcome::Transferred(resolved) => {
                            return Ok(LockedOutcome::ShowTransferred { resolved, json });
                        }
                    }
                }
                Prepared::Other(Cmd::Tree {
                    key,
                    all,
                    all_projects,
                    json,
                }) => {
                    let payload = tree_task(
                        reg,
                        names,
                        project,
                        app,
                        key.as_deref(),
                        all,
                        all_projects,
                        &prefix_assumed_keys,
                        now,
                        json,
                        stderr,
                    )?;
                    return Ok(LockedOutcome::Tree(Box::new(payload)));
                }
                _ => {}
            }

            let report = app.reconcile(now).map_err(|err| {
                if project.backend == BackendKind::Remote && err.is_unavailable() {
                    format!("{}; nothing was changed", reconcile_error(project, err)).into()
                } else {
                    reconcile_error(project, err)
                }
            })?;
            check_fresh_remote_prefix(names, project, app, &prefix_assumed_keys)?;
            collect_reconcile_warnings(&report, stderr);
            if matches!(&prepared, Prepared::Other(Cmd::Claim(_) | Cmd::Release(_))) {
                require_complete_ownership_scan(&report)?;
            }
            if (matches!(
                &prepared,
                Prepared::Other(Cmd::Depends { .. } | Cmd::Parent { .. })
            ) && report.held_from_list > 0)
                || (matches!(
                    &prepared,
                    Prepared::Other(Cmd::Depends { .. } | Cmd::Parent { .. } | Cmd::Rm { .. })
                ) && report.scan_rejected.is_some())
            {
                let mut paths = report.unreadable_paths.clone();
                paths.extend(report.unmaterialised_paths.iter().cloned());
                let detail = if paths.is_empty() {
                    String::new()
                } else {
                    let safe: Vec<String> = paths.iter().map(|p| terminal_safe(p)).collect();
                    format!(" ({})", cadet_app::format_path_list(&safe))
                };
                return Err(format!(
                    "cannot safely resolve task keys or references while reconciliation is incomplete{detail}"
                )
                .into());
            }
            // Reconcile runs ahead of every command, reads included, and it is where
            // a duplicate the resolver could not settle gets held back out of the
            // task list. That has to be visible on `cadet ls` too, not only after a
            // write — a silently shorter list is how the user finds out otherwise.
            collect_warnings(app, stderr);

            let command = match prepared {
                Prepared::Add { mut draft, parent } => {
                    if let Some(raw_parent) = parent {
                        check_not_blank(&raw_parent)?;
                        draft.parent = Some(resolve_link(
                            reg,
                            project,
                            app,
                            names,
                            &raw_parent,
                            explicit_flag,
                            true,
                            &mut None,
                        )?);
                    }
                    let outcome = app.add_with_outcome(draft)?;
                    let t = outcome.task;
                    let stdout = format!(
                        "{}  {}\n",
                        format_write_key(names, &t.key, false),
                        terminal_safe(&t.title)
                    );
                    let mut post_stderr = Vec::new();
                    if let Some((parent_label, state)) = outcome.parent_terminal {
                        post_stderr.push(format!(
                            "note: parent {} is already {} (it stays {})",
                            terminal_safe(&parent_label),
                            terminal_safe(&state),
                            terminal_safe(&state),
                        ));
                    }
                    collect_warnings(app, &mut post_stderr);
                    return Ok(LockedOutcome::Done(CommandOutput {
                        stdout,
                        post_stderr,
                        saved_notice: Some("the change was saved"),
                        error: None,
                    }));
                }
                Prepared::AddError(error) => return Err(error),
                Prepared::EditBody {
                    key,
                    raw,
                    expected,
                    append,
                } => {
                    let k = parse_key(reg, app, names, &key)?;
                    let written_key = format_write_key(names, &k, foreign_write);
                    let edit = if append {
                        BodyEdit::Append(format_body_file_text(&raw))
                    } else {
                        let body = if app.exact_body() {
                            raw
                        } else {
                            format_body_file_text(&raw)
                        };
                        BodyEdit::Replace { body, expected }
                    };
                    let conflict_help = match &edit {
                        BodyEdit::Replace {
                            expected: Some(_), ..
                        } => {
                            Some("review the current task and pass its revision to `--if-revision`")
                        }
                        BodyEdit::Append(_) => {
                            Some("review the current task before appending again")
                        }
                        BodyEdit::Replace { expected: None, .. } => None,
                    };
                    let changed = app.edit_body(&k, edit).map_err(|err| match (err, conflict_help) {
                        (AppError::Backend(BackendError::RevisionMismatch), Some(help)) => {
                            let show_key = format_write_key(names, &k, foreign_write || explicit_flag);
                            AppError::Refused(format!(
                                "{written_key} changed since it was read. Its revision includes the description, state, and other task fields. This command did not write the description. Run `cadet show {show_key} --json` to {help}"
                            ))
                        }
                        (err, _) => err,
                    })?;
                    if !changed {
                        stderr.push(format!("note: {written_key} was not changed"));
                        return Ok(LockedOutcome::Done(CommandOutput {
                            stdout: String::new(),
                            post_stderr: Vec::new(),
                            saved_notice: None,
                            error: None,
                        }));
                    }
                    let mut post_stderr = Vec::new();
                    collect_warnings(app, &mut post_stderr);
                    let stdout = if foreign_write {
                        format!("{written_key}\n")
                    } else {
                        String::new()
                    };
                    return Ok(LockedOutcome::Done(CommandOutput {
                        stdout,
                        post_stderr,
                        saved_notice: Some("the change was saved"),
                        error: None,
                    }));
                }
                Prepared::Other(command) => command,
            };

            let release = matches!(&command, Cmd::Release(_));
            let reconciled = report.scan_rejected.is_none() && report.held_from_list == 0;
            match command {
                Cmd::Claim(args) | Cmd::Release(args) => {
                    let cfg = load_config_for_app(project, app)?.0;
                    if !cfg.fields.iter().any(|field| {
                        field.name == "owner" && field.ty == FieldType::Str && !field.required
                    }) {
                        return Err(
                            "claim and release require an optional string owner field".into()
                        );
                    }
                    if args.owner.trim().is_empty()
                        || args.owner.trim() != args.owner
                        || args.owner.contains(['\n', '\r'])
                        || args.from == args.to
                    {
                        return Err(
                            "owner must be nonempty, trimmed and single-line; states must differ"
                                .into(),
                        );
                    }
                    let uid = TaskUid::parse(&args.uid).ok_or("invalid task UID")?;
                    let key = parse_key(reg, app, names, &args.key)?;
                    let mut changes = TaskChanges {
                        state: Some(args.to),
                        ..Default::default()
                    };
                    changes.fields.insert(
                        "owner".into(),
                        if release {
                            None
                        } else {
                            Some(FieldValue::Str(args.owner.clone()))
                        },
                    );
                    let task = app.update_checked(
                        &key,
                        changes,
                        Some((&uid, &args.from, release.then_some(args.owner.as_str()))),
                    )?;
                    let mut post_stderr = Vec::new();
                    let stdout = if args.json {
                        let deps = app.task_dependencies(&task).unwrap_or_else(|error| {
                            stderr.push(format!("warning: {}", terminal_safe(&error.to_string())));
                            task.depends_on
                                .iter()
                                .map(|uid| Dependency {
                                    uid: uid.clone(),
                                    project: None,
                                    key: None,
                                    state: None,
                                    title: None,
                                    reason: Some("incomplete_snapshot"),
                                })
                                .collect()
                        });
                        let mut warnings = Vec::new();
                        let hierarchy = match app.task_hierarchy(&task) {
                            Ok(h) => {
                                for w in &h.warnings {
                                    post_stderr.push(format!("warning: {}", terminal_safe(w)));
                                }
                                warnings.extend(h.warnings.clone());
                                Some(h)
                            }
                            Err(error) => {
                                post_stderr.push(format!(
                                    "warning: {}",
                                    terminal_safe(&error.to_string())
                                ));
                                None
                            }
                        };
                        format!(
                            "{}\n",
                            serde_json::to_string(
                                &json::ShowOutput::new(json::TaskOutput::from_task(
                                    names,
                                    &task,
                                    &deps,
                                    hierarchy.as_ref(),
                                ))
                                .with_meta(false, None, warnings)
                            )?
                        )
                    } else {
                        format!(
                            "{}  {}\n",
                            format_write_key(names, &task.key, foreign_write),
                            terminal_safe(&task.title)
                        )
                    };
                    collect_warnings(app, &mut post_stderr);
                    Ok(LockedOutcome::Done(CommandOutput {
                        stdout,
                        post_stderr,
                        saved_notice: Some("the change was saved"),
                        error: None,
                    }))
                }
                Cmd::Depends { cmd } => {
                    let add = matches!(&cmd, DependsCmd::Add { .. });
                    let (key, prerequisite) = match cmd {
                        DependsCmd::Add { key, prerequisite }
                        | DependsCmd::Remove { key, prerequisite } => (key, prerequisite),
                    };
                    let mut keys = None;
                    let key = lookup::resolve_key(reg, app, names, &key, Titles::Match, &mut keys)?;
                    check_not_blank(&prerequisite)?;
                    let req = prerequisite.trim();
                    let is_remove_bare_uid = !add && TaskUid::parse(req).is_some();
                    let is_remove_link = !add
                        && (DependencyLink::parse(req).is_some()
                            || app.get_by_key(&key)?.depends_on.contains(&prerequisite));
                    let client_number =
                        names.prefix().is_some() && lookup::parse_number(req).is_some();
                    if foreign_write
                        && !is_remove_link
                        && !client_number
                        && lookup::split_qualified_key(req).is_none()
                        && lookup::parse_bare_full_key(req).is_none()
                    {
                        let expected = if add {
                            "the full key (e.g. `PREFIX-1` or `<project>/PREFIX-1`)"
                        } else {
                            "the full key (e.g. `PREFIX-1` or `<project>/PREFIX-1`) or its UID"
                        };
                        return Err(format!(
                            "cannot use `{}` as a prerequisite when `{}` is outside the current project — write {expected}",
                            terminal_safe(req),
                            format_write_key(names, &key, true)
                        )
                        .into());
                    }
                    let task = if is_remove_bare_uid {
                        app.remove_dependency_by_uid(&key, req)?
                    } else if is_remove_link {
                        let raw_target = if DependencyLink::parse(req).is_some() {
                            req
                        } else {
                            &prerequisite
                        };
                        app.change_dependency(&key, raw_target, false)?
                    } else {
                        let target = resolve_dependency_link(
                            reg,
                            project,
                            app,
                            names,
                            &prerequisite,
                            explicit_flag,
                            add,
                            &mut keys,
                        )?
                        .canonical();
                        app.change_dependency(&key, &target, add)?
                    };
                    let stdout = format!(
                        "{}  {}\n",
                        format_write_key(names, &task.key, foreign_write),
                        terminal_safe(&task.title)
                    );
                    let mut post_stderr = Vec::new();
                    collect_warnings(app, &mut post_stderr);
                    Ok(LockedOutcome::Done(CommandOutput {
                        stdout,
                        post_stderr,
                        saved_notice: Some("the change was saved"),
                        error: None,
                    }))
                }
                Cmd::Parent { cmd } => match cmd {
                    ParentCmd::Set { key, parent } => {
                        let mut keys = None;
                        let key =
                            lookup::resolve_key(reg, app, names, &key, Titles::Match, &mut keys)?;
                        check_not_blank(&parent)?;
                        let req = parent.trim();
                        if foreign_write
                            && !(names.prefix().is_some() && lookup::parse_number(req).is_some())
                            && lookup::split_qualified_key(req).is_none()
                            && lookup::parse_bare_full_key(req).is_none()
                        {
                            return Err(format!(
                                "cannot use `{}` as a parent when the target task is outside the current project — write the full key (e.g. `PREFIX-1` or `<project>/PREFIX-1`)",
                                terminal_safe(req),
                            )
                            .into());
                        }
                        let parent_uid = resolve_link(
                            reg,
                            project,
                            app,
                            names,
                            &parent,
                            explicit_flag,
                            true,
                            &mut keys,
                        )?;
                        let outcome = app.set_parent(&key, &parent_uid)?;
                        let stdout = format!(
                            "{}  {}\n",
                            format_write_key(names, &outcome.task.key, foreign_write),
                            terminal_safe(&outcome.task.title)
                        );
                        let mut post_stderr = Vec::new();
                        if let Some((parent_label, state)) = outcome.parent_terminal {
                            post_stderr.push(format!(
                                "note: parent {} is already {} (it stays {})",
                                terminal_safe(&parent_label),
                                terminal_safe(&state),
                                terminal_safe(&state),
                            ));
                        }
                        collect_warnings(app, &mut post_stderr);
                        Ok(LockedOutcome::Done(CommandOutput {
                            stdout,
                            post_stderr,
                            saved_notice: Some("the change was saved"),
                            error: None,
                        }))
                    }
                    ParentCmd::Remove { key } => {
                        let key = parse_key(reg, app, names, &key)?;
                        let task = app.remove_parent(&key)?;
                        let stdout = format!(
                            "{}  {}\n",
                            format_write_key(names, &task.key, foreign_write),
                            terminal_safe(&task.title)
                        );
                        let mut post_stderr = Vec::new();
                        collect_warnings(app, &mut post_stderr);
                        Ok(LockedOutcome::Done(CommandOutput {
                            stdout,
                            post_stderr,
                            saved_notice: Some("the change was saved"),
                            error: None,
                        }))
                    }
                },
                Cmd::Tree { .. } => unreachable!("handled above"),
                Cmd::Project { .. } | Cmd::Source { .. } => unreachable!("handled above"),
                Cmd::Add { .. } => unreachable!("prepared before opening the app"),
                Cmd::Set { key, assignments } => {
                    let k = parse_key(reg, app, names, &key)?;
                    reject_duplicate_names(&assignments)?;
                    let (cfg, config_path) = load_config_for_app(project, app)?;
                    let mut changes = TaskChanges::default();
                    for pair in &assignments {
                        apply_assignment(
                            &cfg,
                            &mut changes,
                            pair,
                            &config_path,
                            AssignmentMode::ExistingTask { today: today(now)? },
                            app.exact_body(),
                        )?;
                    }
                    let tag_list = assignments
                        .iter()
                        .filter_map(|pair| pair.split_once('='))
                        .find_map(|(name, raw)| (name.trim() == "tags").then_some(raw));
                    let t = match tag_list {
                        Some(raw) if app.exact_tags() => {
                            let current = app.get_by_key(&k)?;
                            check_tag_list(raw, &current.tags)?;
                            app.update_with_expected_revision_and_values(
                                &current.uid,
                                &revision(&current),
                                None,
                                None,
                                Some(&current.tags),
                                changes,
                            )?
                        }
                        _ => app.update(&k, changes)?,
                    };
                    let stdout = format!(
                        "{}  {}\n",
                        format_write_key(names, &k, foreign_write),
                        terminal_safe(&t.title)
                    );
                    let mut post_stderr = Vec::new();
                    collect_warnings(app, &mut post_stderr);
                    Ok(LockedOutcome::Done(CommandOutput {
                        stdout,
                        post_stderr,
                        saved_notice: Some("the change was saved"),
                        error: None,
                    }))
                }
                Cmd::Ls { .. } => unreachable!("handled above"),
                Cmd::Edit {
                    key,
                    body_file: None,
                    append_body_file: None,
                    ..
                } => {
                    let k = parse_key(reg, app, names, &key)?;
                    let original = app.edit_text(&k)?;
                    Draft::sweep(&reg.root, std::time::SystemTime::now());
                    for path in Draft::others(&reg.root, &original.uid) {
                        stderr.push(format!(
                            "note: another edit of {} is still open or was not saved; its text is in {}",
                            names.client_key(&k), path.display()
                        ));
                    }
                    let draft = Draft::create(&reg.root, &original)?;
                    Ok(LockedOutcome::Edit {
                        key: k,
                        original,
                        draft,
                    })
                }
                Cmd::Edit { .. } => unreachable!("prepared before locking"),
                Cmd::Show { .. } => unreachable!("handled above"),
                Cmd::Done { keys, force, json } => {
                    let resolved = resolve_keys(reg, app, names, &keys, Titles::Match)?;
                    match app.complete_tasks_with_force(&resolved, reconciled, force) {
                        Ok(report) => Ok(LockedOutcome::Done(format_state_change(
                            names,
                            app,
                            report,
                            json,
                            true,
                            foreign_write,
                        )?)),
                        Err(AppError::NoTerminalState { project }) => Err(format!(
                            "project `{}` has no terminal states configured, so `cadet done` cannot complete tasks — configure `workflow.terminal` or use `cadet mv <key> <state>`",
                            terminal_safe(&project)
                        )
                        .into()),
                        Err(AppError::MultipleTerminalStates { states, .. }) => {
                            let targets = app.resolve_task_uids(&resolved)?;
                            Ok(LockedOutcome::DonePrompt {
                                targets,
                                states,
                                force,
                                json,
                            })
                        }
                        Err(err) => Err(err.into()),
                    }
                }
                Cmd::Mv {
                    key,
                    state,
                    force,
                    json,
                } => {
                    let k = parse_key(reg, app, names, &key)?;
                    let report = app.move_task_with_force(&k, &state, reconciled, force)?;
                    Ok(LockedOutcome::Done(format_state_change(
                        names,
                        app,
                        report,
                        json,
                        false,
                        foreign_write,
                    )?))
                }
                Cmd::Transfer { .. } => unreachable!("handled before locking"),
                Cmd::Rm { keys } => {
                    let report =
                        app.delete_many(&resolve_keys(reg, app, names, &keys, Titles::Refuse)?)?;
                    let mut stdout = String::new();
                    for k in &report.keys {
                        let key = format_write_key(names, k, foreign_write);
                        output::push_line(&mut stdout, format_args!("{key} removed"));
                    }
                    let mut post_stderr = Vec::new();
                    collect_warnings(app, &mut post_stderr);
                    Ok(LockedOutcome::Done(CommandOutput {
                        stdout,
                        post_stderr,
                        saved_notice: (!report.keys.is_empty()).then_some("the change was saved"),
                        error: report.error.map(Into::into),
                    }))
                }
                Cmd::Adopt => {
                    // `LocalDbBackend::adopt` is never actually reached: reconcile
                    // short-circuits `Outcome::Adopt` the moment an observed entry
                    // already carries a uid, and every row a local-db backend serves
                    // has one by construction — there are no loose rows for it to
                    // find. Left unchecked, `adopt_pending` would run to completion
                    // and print "adopted 0 note(s)", a fake success spec §6
                    // explicitly rules out. Gate here, on the project's backend
                    // kind, before the call.
                    if project.backend == BackendKind::LocalDb {
                        return Err(
                            "this backend does not support adopt — a local-db project has no loose notes to adopt; every task is already written with a uid"
                                .into(),
                        );
                    }
                    let r = app.adopt_pending(now)?;
                    collect_warnings(app, stderr);
                    // "adopted 0 note(s)" over a run that held every note back is the
                    // same fake success the local-db gate above rules out.
                    if r.adopted + r.copies == 0 && r.held_adoptions > 0 {
                        if r.held_write_adoptions == r.held_adoptions {
                            return Err(format!(
                                "no note could be adopted — {} note(s) could not be written \
                                 (see the warnings above)",
                                r.held_adoptions
                            )
                            .into());
                        }
                        if r.held_write_adoptions > 0 {
                            return Err(format!(
                                "no note could be adopted — {} note(s) are held back (key numbers \
                                 exhausted or unwritable; see the warnings above)",
                                r.held_adoptions
                            )
                            .into());
                        }
                        return Err(format!(
                            "no note could be adopted — {} note(s) are held back until the key \
                             number(s) above are resolved",
                            r.held_adoptions
                        )
                        .into());
                    }
                    // A forced `PendingCopy` lands in `copies`, not `adopted` — both
                    // are notes the user just asked to be given an identity.
                    let stdout = format!("adopted {} note(s)\n", r.adopted + r.copies);
                    Ok(LockedOutcome::Done(CommandOutput {
                        stdout,
                        post_stderr: Vec::new(),
                        saved_notice: (r.adopted + r.copies > 0).then_some("the change was saved"),
                        error: None,
                    }))
                }
                Cmd::Doctor {
                    cmd: Some(DoctorCmd::AcceptMissing { .. }),
                } => unreachable!("handled before locking"),
                Cmd::Doctor {
                    cmd: Some(DoctorCmd::RepairState { from, to }),
                } => {
                    if report.held_from_list > 0 {
                        return Err(format!(
                            "{} task(s) are held back from the list, so the tasks in `{from}` cannot be \
                             enumerated — resolve the duplicate key(s) above first and run this again",
                            report.held_from_list
                        )
                        .into());
                    }
                    // A rejected scan reports no holds at all, so the count above
                    // cannot speak for a listing this pass never assembled.
                    if report.scan_rejected.is_some() || report.incomplete_scan {
                        let status = if report.scan_rejected.is_some() {
                            "was rejected"
                        } else {
                            "is incomplete"
                        };
                        return Err(format!(
                            "the scan {status}, so the tasks in `{from}` cannot be enumerated — \
                             fix the unreadable file(s) named above and run this again"
                        )
                        .into());
                    }
                    let filter = TaskFilter {
                        states: vec![from.clone()],
                        ..Default::default()
                    };
                    let keys: Vec<TaskKey> = app
                        .list_filtered(true, &filter)?
                        .into_iter()
                        .map(|s| s.key)
                        .collect();
                    let (stdout, saved_notice) = if keys.is_empty() {
                        (format!("no tasks are in `{from}`\n"), None)
                    } else {
                        let moved = app.move_tasks(&keys, &to)?;
                        (
                            format!("moved {moved} task(s) from `{from}` to `{to}`\n"),
                            Some("the change was saved"),
                        )
                    };
                    Ok(LockedOutcome::Done(CommandOutput {
                        stdout,
                        post_stderr: Vec::new(),
                        saved_notice,
                        error: None,
                    }))
                }
                Cmd::Doctor { cmd: None } => {
                    let mut stdout = String::new();
                    output::push_line(
                        &mut stdout,
                        format_args!(
                            "adopted: {}  pending: {}",
                            report.adopted, report.pending_adoption
                        ),
                    );
                    output::push_line(
                        &mut stdout,
                        format_args!("pending deletions: {}", report.pending_deletion),
                    );
                    let renumbers = match app.renumber_status() {
                        Ok(r) => r,
                        Err(e) => {
                            return Ok(LockedOutcome::Done(CommandOutput {
                                stdout,
                                post_stderr: Vec::new(),
                                saved_notice: None,
                                error: Some(e.into()),
                            }));
                        }
                    };
                    output::push_line(
                        &mut stdout,
                        format_args!(
                            "renumbered: {}  pending renumber: {}",
                            renumbers.recorded, renumbers.pending
                        ),
                    );
                    let stranded = match app.stranded() {
                        Ok(s) => s,
                        Err(e) => {
                            return Ok(LockedOutcome::Done(CommandOutput {
                                stdout,
                                post_stderr: Vec::new(),
                                saved_notice: None,
                                error: Some(e.into()),
                            }));
                        }
                    };
                    if !stranded.is_empty() {
                        let mut states: Vec<String> =
                            stranded.iter().map(|s| terminal_safe(&s.state)).collect();
                        states.sort_unstable();
                        states.dedup();
                        output::push_line(
                            &mut stdout,
                            format_args!(
                                "stranded: {} task(s) in undeclared state(s): {}",
                                stranded.len(),
                                states.join(", ")
                            ),
                        );
                        output::push_line(
                            &mut stdout,
                            format_args!(
                                "  nothing can be written to these until they move — \
                                 `cadet doctor repair-state <from> <to>`"
                            ),
                        );
                    }
                    if !report.unreadable_paths.is_empty() {
                        let safe: Vec<String> = report
                            .unreadable_paths
                            .iter()
                            .map(|p| terminal_safe(p))
                            .collect();
                        output::push_line(
                            &mut stdout,
                            format_args!(
                                "unreadable files: {}",
                                cadet_app::format_path_list(&safe)
                            ),
                        );
                    }
                    if !report.unmaterialised_paths.is_empty() {
                        let safe: Vec<String> = report
                            .unmaterialised_paths
                            .iter()
                            .map(|p| terminal_safe(p))
                            .collect();
                        output::push_line(
                            &mut stdout,
                            format_args!(
                                "not downloaded yet: {}",
                                cadet_app::format_path_list(&safe)
                            ),
                        );
                    }
                    for held in report.held_writes.iter().take(5) {
                        output::push_line(
                            &mut stdout,
                            format_args!(
                                "unwritable file: {} ({})",
                                terminal_safe(&held.path),
                                terminal_safe(&held.reason)
                            ),
                        );
                    }
                    if report.held_writes.len() > 5 {
                        output::push_line(
                            &mut stdout,
                            format_args!(
                                "  ... and {} more unwritable file(s)",
                                report.held_writes.len() - 5
                            ),
                        );
                    }
                    if report.scan_rejected.is_some() {
                        output::push_line(
                            &mut stdout,
                            format_args!("scan rejected — see the warning above"),
                        );
                    } else if report.incomplete_scan {
                        output::push_line(
                            &mut stdout,
                            format_args!("scan incomplete — see the warning above"),
                        );
                    }
                    let (dup_prefixes, prefix_errors) = reg.duplicate_prefixes();
                    let adapters = adapters();
                    match cadet_sources::prefix_warnings_with_adapters(reg, &adapters) {
                        Ok(warnings) => {
                            for warning in warnings {
                                output::push_line(
                                    &mut stdout,
                                    format_args!("{}", terminal_safe(&warning)),
                                );
                            }
                        }
                        Err(error) => output::push_line(
                            &mut stdout,
                            format_args!(
                                "prefix check failed: {}",
                                terminal_safe(&error.to_string())
                            ),
                        ),
                    }
                    for (prefix, projects) in dup_prefixes {
                        let safe_projects: Vec<String> =
                            projects.iter().map(|p| terminal_safe(p)).collect();
                        output::push_line(
                            &mut stdout,
                            format_args!(
                                "shared prefix: `{}` is used by {}",
                                terminal_safe(&prefix),
                                safe_projects.join(", ")
                            ),
                        );
                    }
                    for err in prefix_errors {
                        output::push_line(
                            &mut stdout,
                            format_args!("prefix check failed: {}", terminal_safe(&err)),
                        );
                    }
                    match app.open_prefix_migration() {
                        Ok(Some(active)) => {
                            output::push_line(
                                &mut stdout,
                                format_args!(
                                    "open {}: {} -> {} ({}) — {}",
                                    active.kind_label(),
                                    terminal_safe(&active.from_prefix),
                                    terminal_safe(&active.to_prefix),
                                    active.stage.label(),
                                    terminal_safe(&active.recovery_hint()),
                                ),
                            );
                        }
                        Ok(None) => {}
                        Err(e) => {
                            output::push_line(
                                &mut stdout,
                                format_args!(
                                    "prefix migration check failed: {}",
                                    terminal_safe(&e.to_string())
                                ),
                            );
                        }
                    }
                    let mut open_source_keys: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    match app.open_transfers_for_project() {
                        Ok((open, malformed)) => {
                            for t in open {
                                if t.source_project == project.id {
                                    open_source_keys.insert(t.source_key.clone());
                                }
                                if t.stage == cadet_app::TransferStage::SourceRemoved {
                                    output::push_line(
                                        &mut stdout,
                                        format_args!(
                                            "open transfer: {}/{} -> {} ({}) — finish with `{}`",
                                            terminal_safe(&t.source_project),
                                            terminal_safe(&t.source_key),
                                            terminal_safe(&t.target_project),
                                            transfer::stage_label(t.stage),
                                            terminal_safe(&t.resume_command()),
                                        ),
                                    );
                                } else {
                                    output::push_line(
                                        &mut stdout,
                                        format_args!(
                                            "open transfer: {}/{} -> {} ({}) — finish with `{}` or cancel with `{}`",
                                            terminal_safe(&t.source_project),
                                            terminal_safe(&t.source_key),
                                            terminal_safe(&t.target_project),
                                            transfer::stage_label(t.stage),
                                            terminal_safe(&t.resume_command()),
                                            terminal_safe(&t.cancel_command()),
                                        ),
                                    );
                                }
                            }
                            for (path, reason) in malformed {
                                let first = reason.lines().next().unwrap_or(&reason).trim();
                                output::push_line(
                                    &mut stdout,
                                    format_args!(
                                        "malformed transfer intent: {} ({})",
                                        terminal_safe(&path),
                                        terminal_safe(first),
                                    ),
                                );
                            }
                        }
                        Err(e) => {
                            output::push_line(
                                &mut stdout,
                                format_args!(
                                    "open transfer check failed: {}",
                                    terminal_safe(&e.to_string())
                                ),
                            );
                        }
                    }
                    match app.open_transfer_batches_for_project() {
                        Ok((batches, malformed_batches)) => {
                            for b in batches {
                                output::push_line(
                                    &mut stdout,
                                    format_args!(
                                        "open transfer batch: {}/{} -> {} ({} task(s)) — finish with `{}` or cancel with `{}`",
                                        terminal_safe(&b.source_project),
                                        terminal_safe(b.primary_key()),
                                        terminal_safe(&b.target_project),
                                        b.items.len(),
                                        terminal_safe(&b.resume_command()),
                                        terminal_safe(&b.cancel_command()),
                                    ),
                                );
                            }
                            for (path, reason) in malformed_batches {
                                let first = reason.lines().next().unwrap_or(&reason).trim();
                                output::push_line(
                                    &mut stdout,
                                    format_args!(
                                        "malformed transfer batch: {} ({}) — if no sub-task transfer is in progress, delete this file to clear the blocker",
                                        terminal_safe(&path),
                                        terminal_safe(first),
                                    ),
                                );
                            }
                        }
                        Err(e) => {
                            output::push_line(
                                &mut stdout,
                                format_args!(
                                    "open transfer batch check failed: {}",
                                    terminal_safe(&e.to_string())
                                ),
                            );
                        }
                    }
                    match app.list_transfers() {
                        Ok(transfers) => {
                            for (path, reason) in transfers.malformed {
                                let first = reason.lines().next().unwrap_or(&reason).trim();
                                output::push_line(
                                    &mut stdout,
                                    format_args!(
                                        "malformed transfer record: {} ({})",
                                        terminal_safe(&path),
                                        terminal_safe(first),
                                    ),
                                );
                            }
                            if let Ok(live) = app.list(true) {
                                let live_keys: std::collections::HashSet<TaskKey> =
                                    live.into_iter().map(|t| t.key).collect();
                                for rec in transfers.records {
                                    if live_keys.contains(&rec.from_key)
                                        && !open_source_keys.contains(&rec.from_key.to_string())
                                    {
                                        output::push_line(
                                            &mut stdout,
                                            format_args!(
                                                "transferred key reused: {} is both a live task and a transfer record to {}/{}",
                                                terminal_safe(&rec.from_key.to_string()),
                                                terminal_safe(&rec.to_project),
                                                terminal_safe(
                                                    &ProjectNames::new(reg, &rec.to_project)
                                                        .client_key(&rec.to_key)
                                                        .to_string()
                                                ),
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            output::push_line(
                                &mut stdout,
                                format_args!(
                                    "transfer record check failed: {}",
                                    terminal_safe(&e.to_string())
                                ),
                            );
                        }
                    }
                    Ok(LockedOutcome::Done(CommandOutput {
                        stdout,
                        post_stderr: Vec::new(),
                        saved_notice: None,
                        error: None,
                    }))
                }
                Cmd::Undo { op, force } => match op {
                    Some(op) => Ok(LockedOutcome::Done(run_undo_op(app, &op, force, now)?)),
                    None => {
                        let refused = |e| undo_refused(app, e);
                        let next = app.next_undo(force).map_err(refused)?;
                        Ok(LockedOutcome::UndoPrompt { next, force })
                    }
                },
            }
        },
    );

    let (outcome, pre_stderr, trailing_warnings) = match outcome {
        LockedResult::Ok {
            value,
            pre_stderr,
            trailing_warnings,
        } => (value, pre_stderr, trailing_warnings),
        LockedResult::Err { error, stderr } => {
            output::write_stderr_lines(&stderr);
            return Err(error);
        }
    };
    output::write_stderr_lines(&pre_stderr);

    match outcome {
        LockedOutcome::Done(out) => {
            emit_command_output(out, &trailing_warnings, unchecked_warning.as_deref())?;
        }
        LockedOutcome::List { tasks, json } => {
            let stdout = format_list(names, &tasks, json)?;
            let res =
                output::write_stdout(&stdout).map_err(|e| output::stdout_write_error(e, None));
            output::write_stderr_lines(&trailing_warnings);
            return res;
        }
        LockedOutcome::Show(payload) => {
            let stdout = payload.render(names)?;
            let res =
                output::write_stdout(&stdout).map_err(|e| output::stdout_write_error(e, None));
            output::write_stderr_lines(&trailing_warnings);
            return res;
        }
        LockedOutcome::Tree(payload) => {
            let stdout = payload.render(names, &project.id)?;
            let res =
                output::write_stdout(&stdout).map_err(|e| output::stdout_write_error(e, None));
            output::write_stderr_lines(&trailing_warnings);
            return res;
        }
        LockedOutcome::ShowTransferred { resolved, json } => {
            output::write_stderr_lines(&trailing_warnings);
            return render_transferred_show(reg, resolved, json, now);
        }
        LockedOutcome::Edit {
            key: k,
            original,
            draft,
        } => {
            output::write_stderr_lines(&trailing_warnings);
            if let Err(e) = spawn_editor(draft.path()) {
                draft.discard();
                return Err(e);
            }
            let kept = |e: &dyn std::fmt::Display| {
                format!("{e}; your edit is saved in {}", draft.path().display())
            };
            let edited = draft.read().map_err(|e| kept(&e))?;
            let written_key = format_write_key(names, &k, foreign_write);
            if edited == original.text {
                output::write_stderr_line(&format!(
                    "note: {written_key} was not changed. If your editor is still open, what you save there goes to {} and not to the task; set $EDITOR to make it wait, such as `code --wait`",
                    draft.path().display()
                ));
                return Ok(());
            }
            let lock = lock_project(reg, &project).map_err(|e| kept(&e))?;
            match with_locked_app(reg, &project, lock, false, None, |app, stderr| {
                app.save_edit(&k, original, edited).map_err(|e| match e {
                    AppError::Backend(BackendError::NotFound) => {
                        format!("{} is no longer there", names.client_key(&k))
                    }
                    e => e.to_string(),
                })?;
                draft.discard();
                // A fresh clock read: editing can take minutes, and the grace
                // periods reconcile applies are measured against it.
                let reconciled = app.reconcile(jiff_now_ms());
                collect_warnings(app, stderr);
                match reconciled {
                    Ok(report) => {
                        collect_reconcile_warnings(&report, stderr);
                    }
                    Err(e) => stderr.push(format!(
                        "⚠ the edit is saved, but the task list could not be refreshed: {}",
                        terminal_safe(&e.to_string())
                    )),
                }
                Ok(())
            }) {
                LockedResult::Ok {
                    pre_stderr,
                    trailing_warnings,
                    ..
                } => {
                    output::write_stderr_lines(&pre_stderr);
                    if foreign_write {
                        output::write_stdout_line(&written_key).map_err(|e| {
                            output::stdout_write_error(e, Some("the edit was saved"))
                        })?;
                    }
                    output::write_stderr_lines(&trailing_warnings);
                    if let Some(warning) = unchecked_warning {
                        output::write_stderr_line(&warning);
                    }
                }
                LockedResult::Err { error, stderr } => {
                    output::write_stderr_lines(&stderr);
                    return Err(kept(&error).into());
                }
            }
        }
        LockedOutcome::UndoPrompt { next, force } => {
            output::write_stderr_lines(&trailing_warnings);
            // Others may write while the question stands; the id shows if they did.
            output::write_stderr_line(&format!("the last change is {}", undo_line(&next)));
            if !prompt::is_interactive() {
                return Err(format!(
                    "nothing was changed — `cadet undo --op {}{}` takes it back",
                    short_id(&next.id),
                    if force { " --force" } else { "" },
                )
                .into());
            }
            if !prompt::confirm("take it back?")? {
                return Err("nothing was changed".into());
            }
            let lock = lock_project(reg, &project)?;
            let undo_now = jiff_now_ms();
            match with_locked_app(reg, &project, lock, false, None, |app, _stderr| {
                run_undo_op(app, &next.id, force, undo_now)
            }) {
                LockedResult::Ok {
                    value: out,
                    pre_stderr,
                    trailing_warnings,
                } => {
                    output::write_stderr_lines(&pre_stderr);
                    if let Err(err) = output::write_stdout(&out.stdout) {
                        output::write_stderr_lines(&out.post_stderr);
                        output::write_stderr_lines(&trailing_warnings);
                        return Err(output::stdout_write_error(err, out.saved_notice));
                    }
                    output::write_stderr_lines(&out.post_stderr);
                    output::write_stderr_lines(&trailing_warnings);
                }
                LockedResult::Err { error, stderr } => {
                    output::write_stderr_lines(&stderr);
                    return Err(error);
                }
            }
        }
        LockedOutcome::DonePrompt {
            targets,
            states,
            force,
            json,
        } => {
            output::write_stderr_lines(&trailing_warnings);
            if !prompt::is_interactive() {
                let keys: Vec<TaskKey> = targets.iter().map(|(key, _)| key.clone()).collect();
                return Err(multiple_terminal_script_error(
                    &project.id,
                    names,
                    &keys,
                    &states,
                    force,
                    foreign_write || explicit_flag,
                )
                .into());
            }
            let Some(chosen) = prompt_terminal_state(&states)? else {
                return Err("nothing was changed".into());
            };
            let lock = lock_project(reg, &project)?;
            let done_now = jiff_now_ms();
            match with_locked_app(reg, &project, lock, false, None, |app, stderr| {
                let report = app.reconcile(done_now).map_err(|err| {
                    if project.backend == BackendKind::Remote && err.is_unavailable() {
                        format!("{}; nothing was changed", reconcile_error(&project, err)).into()
                    } else {
                        reconcile_error(&project, err)
                    }
                })?;
                collect_reconcile_warnings(&report, stderr);
                collect_warnings(app, stderr);
                let reconciled = report.scan_rejected.is_none() && report.held_from_list == 0;
                let report = app
                    .complete_tasks_to_expected_with_force(&targets, &chosen, reconciled, force)?;
                format_state_change(names, app, report, json, true, foreign_write)
            }) {
                LockedResult::Ok {
                    value: out,
                    pre_stderr,
                    trailing_warnings,
                } => {
                    output::write_stderr_lines(&pre_stderr);
                    emit_command_output(out, &trailing_warnings, unchecked_warning.as_deref())?;
                }
                LockedResult::Err { error, stderr } => {
                    output::write_stderr_lines(&stderr);
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}

/// The local calendar day for a millisecond timestamp. Local, not UTC:
/// `due` has never carried a timezone anywhere in cadet, and a user typing
/// `--due today` means their own day.
fn today(now_ms: i64) -> Result<jiff::civil::Date, jiff::Error> {
    Ok(jiff::Timestamp::from_millisecond(now_ms)?
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .date())
}

pub(crate) fn jiff_now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

const MAX_BODY_FILE_BYTES: usize = 1024 * 1024;

fn read_bounded_utf8<R: std::io::Read>(
    reader: R,
    label: &str,
    flag: &str,
) -> Result<String, String> {
    use std::io::Read;

    let mut bytes = Vec::new();
    reader
        .take((MAX_BODY_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("could not read {label}: {e}"))?;
    if bytes.len() > MAX_BODY_FILE_BYTES {
        return Err(format!(
            "{label} exceeds the {MAX_BODY_FILE_BYTES}-byte (1 MiB) `{flag}` limit"
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| format!("could not read {label}: input is not valid UTF-8"))
}

pub(crate) fn read_body_file(path: &str, flag: &str) -> Result<String, String> {
    if path == "-" {
        return read_bounded_utf8(
            std::io::stdin(),
            &format!("`{flag} -` (standard input)"),
            flag,
        );
    }
    let label = format!("`{path}`");
    let file = std::fs::File::open(path).map_err(|e| format!("could not read {label}: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("could not read {label}: {e}"))?;
    if meta.is_dir() {
        return Err(format!("could not read {label}: is a directory"));
    }
    if meta.len() > MAX_BODY_FILE_BYTES as u64 {
        return Err(format!(
            "{label} exceeds the {MAX_BODY_FILE_BYTES}-byte (1 MiB) `{flag}` limit"
        ));
    }
    read_bounded_utf8(file, &label, flag)
}

pub(crate) fn format_body_file_text(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(raw.len() + 2);
    if !raw.starts_with('\n') && !raw.starts_with("\r\n") {
        out.push('\n');
    }
    out.push_str(raw);
    if !raw.ends_with('\n') {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{lock_project_until, parse_project_config, task_rows, trim_blank_lines};
    use cadet_core::{BackendError, FieldValue, Priority, TaskKey};
    use cadet_registry::{BackendKind, Project, Registry};
    use cadet_store_sqlite::TaskSummary;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn task(key: &str, state: &str, priority: Priority, title: &str) -> TaskSummary {
        TaskSummary {
            uid: format!("uid-{}", key.replace('-', "_")),
            key: TaskKey::parse(key).unwrap(),
            title: title.to_string(),
            state: state.to_string(),
            updated: None,
            due: None,
            priority,
            tags: Vec::new(),
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::<String, FieldValue>::new(),
        }
    }

    fn byte_column(row: &str, value: &str) -> usize {
        row.find(value)
            .unwrap_or_else(|| panic!("missing {value:?} in row {row:?}"))
    }

    fn char_column(row: &str, value: &str) -> usize {
        row[..byte_column(row, value)].chars().count()
    }

    #[test]
    fn lock_project_until_honors_expired_and_short_deadlines_without_resetting() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        let project = Project {
            id: "p".into(),
            path: Some(proj),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: Vec::new(),
        };
        let mut reg = Registry::load_from(home).unwrap();
        reg.projects.push(project.clone());
        reg.save().unwrap();

        let shared_holder = reg.lock_tasks_shared(&project, |_| {}).unwrap();
        let expired = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        let start = Instant::now();
        let err = lock_project_until(&reg, &project, expired, true).unwrap_err();
        let elapsed = start.elapsed();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            elapsed < Duration::from_secs(1),
            "expired deadline started a fresh wait: {elapsed:?}"
        );
        let expired_entries: Vec<String> = std::fs::read_dir(reg.root.join("locks"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !expired_entries.iter().any(|name| name.ends_with(".queue")),
            "expired deadline created a lock queue: {expired_entries:?}"
        );

        let remaining = Duration::from_millis(80);
        let start = Instant::now();
        let err = lock_project_until(&reg, &project, start + remaining, true).unwrap_err();
        let elapsed = start.elapsed();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            elapsed >= remaining && elapsed < Duration::from_secs(2),
            "short deadline did not match remaining budget: {elapsed:?}"
        );
        drop(shared_holder);
        for entry in std::fs::read_dir(reg.root.join("locks")).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0, "{path:?}");
            }
        }
    }

    #[test]
    fn task_rows_aligns_titles_to_the_widest_state_by_character_count() {
        let wide_state = "待機中待機中待機中";
        let rows = task_rows(&[
            task("T-1", "todo", Priority::Normal, "short-title"),
            task("T-2", wide_state, Priority::Normal, "wide-title"),
        ]);

        let short_title_column = char_column(&rows[0], "short-title");
        let wide_title_column = char_column(&rows[1], "wide-title");
        assert_eq!(
            short_title_column,
            wide_title_column,
            "title columns differed: {short_title_column} != {wide_title_column}\n{}",
            rows.join("\n")
        );
        assert_eq!(
            short_title_column - char_column(&rows[0], "todo"),
            wide_state.chars().count() + 1,
            "short state was not padded to the widest state\n{}",
            rows.join("\n")
        );
    }

    #[test]
    fn task_rows_aligns_states_to_the_widest_key() {
        let wide_key = "LONGPREFIX-1";
        let rows = task_rows(&[
            task(wide_key, "todo", Priority::Normal, "wide-key"),
            task("T-2", "todo", Priority::Normal, "short-key"),
        ]);

        let wide_state_column = byte_column(&rows[0], "todo");
        let short_state_column = byte_column(&rows[1], "todo");
        assert_eq!(
            wide_state_column,
            short_state_column,
            "state columns differed: {wide_state_column} != {short_state_column}\n{}",
            rows.join("\n")
        );
        assert_eq!(
            wide_state_column,
            wide_key.len() + 1,
            "state column should follow the widest key\n{}",
            rows.join("\n")
        );
    }

    #[test]
    fn task_rows_preserves_fitting_rows_and_edges() {
        assert_eq!(task_rows(&[]), Vec::<String>::new());
        assert_eq!(
            task_rows(&[task("T-1", "todo", Priority::Normal, "plain")]),
            vec!["T-1        todo     plain"]
        );
        assert_eq!(
            task_rows(&[task("LONGPREFIX-1", "reviewing", Priority::Normal, "solo")]),
            vec!["LONGPREFIX-1 reviewing solo"]
        );
        assert_eq!(
            task_rows(&[
                task("T-1", "todo", Priority::High, "urgent"),
                task("T-2", "todo", Priority::Normal, "ordinary"),
            ]),
            vec![
                "T-1        todo     high  urgent",
                "T-2        todo           ordinary",
            ]
        );
    }

    #[test]
    fn parse_project_config_names_a_relative_config_path() {
        let err = parse_project_config("not [ valid toml", Path::new("project.toml")).unwrap_err();
        let rendered = err.to_string();
        assert!(
            rendered.contains("malformed project config at "),
            "{rendered}"
        );
        assert!(rendered.contains("project.toml"), "{rendered}");
        assert!(!rendered.contains("task file"), "{rendered}");

        let BackendError::MalformedProjectConfig { path, .. } = err else {
            panic!("expected malformed project config error, got {err:?}");
        };
        assert!(Path::new(&path).is_absolute(), "{path}");
    }

    #[test]
    fn trim_blank_lines_keeps_first_line_indentation() {
        assert_eq!(
            trim_blank_lines("  - nested\n    code"),
            "  - nested\n    code"
        );
        assert_eq!(
            trim_blank_lines("\n  \n  - nested\n    code\n  \n"),
            "  - nested\n    code"
        );
        assert_eq!(
            trim_blank_lines("\r\n  - nested\r\n    code\r\n"),
            "  - nested\r\n    code"
        );
        assert_eq!(trim_blank_lines(""), "");
        assert_eq!(trim_blank_lines("   \n\t\n "), "");
    }

    #[test]
    fn prompt_terminal_state_accepts_name_number_retry_and_eof() {
        use super::prompt_terminal_state_with;
        use std::io::Cursor;

        let states = vec!["shipped".to_string(), "wontfix".to_string()];

        let mut out = Vec::new();
        let got =
            prompt_terminal_state_with(&mut Cursor::new("wontfix\n"), &mut out, &states).unwrap();
        assert_eq!(got.as_deref(), Some("wontfix"));
        let shown = String::from_utf8(out).unwrap();
        assert!(shown.contains("1) shipped") && shown.contains("2) wontfix"));

        let mut out = Vec::new();
        let got = prompt_terminal_state_with(&mut Cursor::new("2\n"), &mut out, &states).unwrap();
        assert_eq!(got.as_deref(), Some("wontfix"));

        let mut out = Vec::new();
        let got = prompt_terminal_state_with(
            &mut Cursor::new("\nnope\n0\n3\nshipped\n"),
            &mut out,
            &states,
        )
        .unwrap();
        assert_eq!(got.as_deref(), Some("shipped"));
        let shown = String::from_utf8(out).unwrap();
        assert!(shown.contains("unknown terminal state `nope`"));
        assert!(shown.contains("choose one of: shipped, wontfix"));

        let mut out = Vec::new();
        let got = prompt_terminal_state_with(&mut Cursor::new(""), &mut out, &states).unwrap();
        assert_eq!(got, None);

        let numeric_states = vec!["2".to_string(), "1".to_string()];
        let mut out = Vec::new();
        let got =
            prompt_terminal_state_with(&mut Cursor::new("1\n"), &mut out, &numeric_states).unwrap();
        assert_eq!(got.as_deref(), Some("1"));
    }
}
