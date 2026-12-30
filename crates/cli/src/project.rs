use crate::TEMPLATE;
use crate::prompt;
use cadet_backend_local_db::LocalDbBackend;
use cadet_backend_markdown::{markdown_files_under, markdown_files_under_filtered};
use cadet_backend_remote::{is_same_address, normalize_base_url};
use cadet_core::{
    Backend, BackendError, Capability, Priorities, Priority, ProjectConfig, TaskFilter, TaskKey,
    TaskPathFilter, Workflow,
};
use cadet_registry::{
    BackendKind, CADET_SOURCE, FilterDecision, Place, Project, Registry, SourceConfig,
};
use cadet_remote_protocol::{validate_new_project_id, validate_project_id};
use cadet_sources::SourceBackend;
use cadet_sources::credentials::{self, Token, TokenError};
use cadet_store_sqlite::SqliteIndex;
use clap::Subcommand;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, Item, TableLike};

/// The `--backend` flag's own type, kept separate from `cadet_registry::BackendKind`
/// the same way `DueArg` is kept separate from `cadet_core::DueBucket` in
/// `main.rs`: clap derives `--help`'s choice list and the "invalid value"
/// rejection straight off this enum, so the type clap renders from must be
/// the one the flag is declared with, not one converted into later.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum BackendArg {
    Markdown,
    LocalDb,
    Remote,
}

impl From<BackendArg> for BackendKind {
    fn from(b: BackendArg) -> Self {
        match b {
            BackendArg::Markdown => BackendKind::Markdown,
            BackendArg::LocalDb => BackendKind::LocalDb,
            BackendArg::Remote => BackendKind::Remote,
        }
    }
}

#[derive(Subcommand)]
pub enum ProjectCmd {
    /// Register a project and create its store: a folder of notes for
    /// `markdown`, a single database file for `local-db`, a remote server
    /// for `remote`, or `<source>/<id>` to create a project on a configured source
    Add {
        /// Project id, or `<source>/<id>` to create a project on a configured source
        id: String,
        /// Where this project's tasks live: `markdown` (a folder of files),
        /// `local-db` (a single SQLite file), or `remote` (a cadet-server).
        /// Defaults to what `<id>` is registered with, else `markdown`.
        #[arg(long, value_enum, ignore_case = true)]
        backend: Option<BackendArg>,
        /// Folder path (`markdown`) or SQLite file path (`local-db`). Defaults to where `<id>` is registered
        #[arg(long)]
        path: Option<String>,
        /// Base URL of the remote server (with `--backend remote`). Defaults
        /// to the one `<id>` is registered with.
        #[arg(long)]
        url: Option<String>,
        /// Project id on the remote server if different from `<id>`
        #[arg(long = "remote-project")]
        remote_project: Option<String>,
        /// Token to save. Anyone on this machine can read it with `ps` while
        /// the command runs, and the shell keeps it in its history: prefer
        /// --token-stdin, or give none to be asked for it.
        #[arg(long, conflicts_with = "token_env")]
        token: Option<String>,
        /// Read the token from standard input
        #[arg(long, conflicts_with_all = ["token", "token_env"])]
        token_stdin: bool,
        /// Environment variable that holds the token
        #[arg(long = "token-env", value_name = "VAR")]
        token_env: Option<String>,
        /// Key prefix for tasks (defaults to the first 4 alphanumeric chars of the project id, uppercased)
        #[arg(long)]
        prefix: Option<String>,
        /// Human-readable project name (defaults to the project id capitalized)
        #[arg(long)]
        name: Option<String>,
        /// Use a path that already has a project.toml, point an id that is in
        /// use at another place, change a standalone remote project's name or
        /// prefix, or create a remote project that does not match client or
        /// server filters. Only id, name and prefix change in an existing
        /// configuration.
        #[arg(long)]
        force: bool,
        /// Use the path even when it already holds many notes
        #[arg(long)]
        yes: bool,
        /// A directory whose contents belong to this project. Running cadet
        /// from inside it selects this project automatically. Repeatable;
        /// `*` matches within one path segment, `**` across segments.
        #[arg(long = "dir")]
        dirs: Vec<String>,
    },
    /// Show or change the directories that select a project
    Dirs {
        /// Project id
        id: String,
        /// Add a directory pattern. Repeatable.
        #[arg(long = "add")]
        add: Vec<String>,
        /// Remove a directory pattern by its exact stored value. Repeatable.
        #[arg(long = "rm")]
        rm: Vec<String>,
    },
    /// Report which project the current directory selects, and why
    Which,
    /// List configured projects
    Ls,
    /// Set the default project
    Use {
        /// Project id (or `<source>/<project>`)
        id: String,
    },
    /// Forget a project. Never deletes its files.
    Rm {
        /// Project id (or `<source>/<project>`)
        id: String,
    },
    /// Show or set the folder new projects are offered under
    Root {
        /// Root folder path to set (omitting prints the current value)
        path: Option<String>,
    },
    /// Show or change the states a task can be in
    State {
        #[command(subcommand)]
        cmd: StateCmd,
    },
    /// Show or change the priority values a task can have
    Priority {
        #[command(subcommand)]
        cmd: PriorityCmd,
    },
    /// Show, rename, or undo a project's key prefix
    Prefix {
        #[command(subcommand)]
        cmd: PrefixCmd,
    },
}

#[derive(Subcommand)]
pub enum PrefixCmd {
    /// Show the current key prefix and any kept old-prefix aliases
    Show { id: Option<String> },
    /// Rename a project's key prefix, keeping the old prefix as a lasting alias
    Rename { to: String, id: Option<String> },
    /// Undo the last prefix rename, or roll back an interrupted one
    Undo { id: Option<String> },
}

/// The workflow's states are edited here rather than by hand so that removing
/// one can see the tasks still in it. A hand edit strands them: every write
/// path refuses a task whose state the workflow no longer declares, so it can
/// no longer be moved, finished, or edited at all. `cadet doctor` is the way
/// back from a hand edit that already happened.
#[derive(Subcommand)]
pub enum StateCmd {
    /// List the states, in order
    Ls {
        /// Project id (defaults to the current project)
        id: Option<String>,
    },
    /// Add a state
    Add {
        /// State name to add
        state: String,
        /// Project id (defaults to the current project)
        id: Option<String>,
        /// Place it after this state. Defaults to last.
        #[arg(long, conflicts_with = "before")]
        after: Option<String>,
        /// Place it before this state
        #[arg(long)]
        before: Option<String>,
        /// Tasks in this state are complete, and hidden from `cadet ls`
        #[arg(long)]
        terminal: bool,
    },
    /// Remove a state
    Rm {
        /// State name to remove
        state: String,
        /// Project id (defaults to the current project)
        id: Option<String>,
        /// Move tasks still in this state here first
        #[arg(long = "move-to")]
        move_to: Option<String>,
    },
    /// Rename a state, moving every task that holds it
    Rename {
        /// Existing state name
        from: String,
        /// New state name
        to: String,
        /// Project id (defaults to the current project)
        id: Option<String>,
    },
    /// Use this project's workflow for every project created from now on
    SetDefault {
        /// Project id (defaults to the current project)
        id: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum PriorityCmd {
    /// List the priority values, highest first
    Ls {
        /// Project id (defaults to the current project)
        id: Option<String>,
    },
    /// Add a priority value
    Add {
        /// Priority value to add
        priority: String,
        /// Project id (defaults to the current project)
        id: Option<String>,
        /// Place it after this priority (lower). Defaults to last.
        #[arg(long, conflicts_with = "before")]
        after: Option<String>,
        /// Place it before this priority (higher)
        #[arg(long)]
        before: Option<String>,
    },
    /// Remove a priority value
    Rm {
        /// Priority value to remove
        priority: String,
        /// Project id (defaults to the current project)
        id: Option<String>,
        /// Move tasks with this priority here first
        #[arg(long = "move-to")]
        move_to: Option<String>,
    },
    /// Rename a priority value, moving every task that holds it
    Rename {
        /// Existing priority value
        from: String,
        /// New priority value
        to: String,
        /// Project id (defaults to the current project)
        id: Option<String>,
    },
    /// Set this project's default priority for new tasks (unlike `state set-default`, this affects only this project)
    SetDefault {
        /// Declared priority value to make the default
        value: String,
        /// Project id (defaults to the current project)
        id: Option<String>,
    },
}

pub fn derive_prefix(id: &str) -> String {
    let cleaned: String = id.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    cleaned.to_ascii_uppercase().chars().take(4).collect()
}

pub fn derive_name(id: &str) -> String {
    let mut c = id.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Expands a leading `~` or `~/…`. Deliberately does not resolve `~user/…` —
/// that names a different account's home directory, which cadet has no way
/// to look up, and silently creating a directory literally named `~user`
/// would be the same bug this function exists to fix, one character wider.
pub fn expand_tilde(raw: &str) -> Result<PathBuf, String> {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir().map(|h| h.join(rest));
    }
    if raw.starts_with('~') {
        return Err(format!(
            "`{raw}` looks like another user's home directory — cadet can't expand `~user`; pass an absolute path instead"
        ));
    }
    Ok(PathBuf::from(raw))
}

fn home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set — cannot expand `~`".to_string())
}

/// Tilde-expands, then makes the result absolute against the current
/// directory. A relative path stored in the registry only works from the
/// directory it was typed in — the registry is the one piece of local state
/// that is not disposable (see `config.rs`), so an entry that stops
/// resolving the moment `cadet` runs from elsewhere defeats the point of it.
pub fn resolve_path(raw: &str) -> Result<PathBuf, String> {
    let expanded = expand_tilde(raw)?;
    std::path::absolute(&expanded).map_err(|e| format!("could not resolve `{raw}`: {e}"))
}

/// Above this many existing notes, a folder is almost certainly somebody's
/// whole document collection rather than an empty place for tasks.
const MANY_NOTES: usize = 50;

/// Counts markdown files with the same walk `MarkdownBackend::markdown_files`
/// uses, so adoption's count cannot silently disagree with adoption's scan.
/// A missing root still counts as zero because that is the ordinary
/// `project add` case before the tasks directory exists.
fn count_markdown(root: &Path, limit: Option<usize>) -> Result<usize, String> {
    if !root.is_dir() {
        return Ok(0);
    }
    markdown_files_under(root, limit)
        .map(|v| v.len())
        .map_err(|e| unscannable(root, e))
}

/// Walks `root` to completion for its errors alone — a directory the scan
/// cannot read is the whole point here, not the count it returns.
fn ensure_scannable(root: &Path, filter: &TaskPathFilter) -> Result<(), String> {
    if !root.is_dir() {
        return Ok(());
    }
    markdown_files_under_filtered(root, filter, None)
        .map(|_| ())
        .map_err(|e| unscannable(root, e))
}

fn unscannable(root: &Path, e: BackendError) -> String {
    let detail = match e {
        BackendError::Io(m) => m,
        other => other.to_string(),
    };
    format!(
        "cannot scan {}: {detail} — every `.md` under a project root becomes a task, \
         so a folder that cannot be counted cannot be adopted. \
         Check file permissions, or point --path elsewhere.",
        root.display()
    )
}

fn parse_project_toml(src: &str, display: &str) -> Result<(DocumentMut, ProjectConfig), String> {
    let refused =
        |e: String| format!("{display} is not a valid project config, so nothing was changed: {e}");
    let config = ProjectConfig::parse(src).map_err(|e| refused(e.to_string()))?;
    let doc: DocumentMut = src
        .parse()
        .map_err(|e: toml_edit::TomlError| refused(e.to_string()))?;
    Ok((doc, config))
}

fn not_written(path: &Path, e: &std::io::Error) -> String {
    format!("could not write {}: {e}", path.display())
}

fn set_text(table: &mut dyn TableLike, key: &str, text: &str) {
    let mut value = toml_edit::Value::from(text);
    match table.get_mut(key) {
        Some(item) if item.as_str() == Some(text) => {}
        Some(item) => {
            if let Some(now) = item.as_value() {
                *value.decor_mut() = now.decor().clone();
            }
            *item = Item::Value(value);
        }
        None => {
            table.insert(key, Item::Value(value));
        }
    }
}

// The registry's default workflow is only for a new project: the tasks of an existing one are
// already in its own states.
fn render_project_toml(
    existing: Option<DocumentMut>,
    id: &str,
    name: &str,
    prefix: &str,
    default_workflow: Option<&Workflow>,
) -> String {
    let is_new = existing.is_none();
    let mut doc =
        existing.unwrap_or_else(|| TEMPLATE.parse().expect("TEMPLATE must be valid TOML"));
    let project = doc["project"]
        .as_table_like_mut()
        .expect("a config without this table is not valid");
    for (key, text) in [("id", id), ("name", name), ("prefix", prefix)] {
        set_text(project, key, text);
    }
    if let Some(wf) = default_workflow.filter(|_| is_new) {
        if !doc.get("workflow").is_some_and(|w| w.is_table()) {
            doc["workflow"] = toml_edit::table();
        }
        wf.write_into(
            doc["workflow"]
                .as_table_mut()
                .expect("just ensured a table"),
        );
    }
    doc.to_string()
}

/// A project's `project.toml`, parsed, with its workflow lifted out. Every
/// `state` subcommand goes through this: read, mutate the `Workflow` value,
/// hand it back to `write_workflow`. Nothing formats a `[workflow]` table by
/// hand, and nothing re-derives the state rules.
enum WorkflowSource {
    Local(PathBuf),
    Remote {
        backend: Box<dyn SourceBackend>,
        version: i64,
        display: String,
    },
}

struct WorkflowFile {
    lock: std::fs::File,
    project: Project,
    migrations_dir: PathBuf,
    source: WorkflowSource,
    doc: toml_edit::DocumentMut,
    workflow: Workflow,
    priorities: Priorities,
}

impl WorkflowFile {
    fn display(&self) -> String {
        match &self.source {
            WorkflowSource::Local(path) => path.display().to_string(),
            WorkflowSource::Remote { display, .. } => display.clone(),
        }
    }
}

fn read_workflow(
    reg: &Registry,
    id: Option<&str>,
    require_write: bool,
    stderr: &mut Vec<String>,
) -> Result<WorkflowFile, String> {
    let cwd = std::env::current_dir().ok();
    let project = crate::dirmatch::resolve(reg, id, cwd.as_deref())?.project;
    let lock = crate::lock_project(reg, &project).map_err(|e| e.to_string())?;
    let (src, source) = match project.backend {
        BackendKind::Remote => {
            let adapters = crate::adapters();
            if require_write
                && let Err(e) = cadet_sources::require_project_capability_with_adapters(
                    reg,
                    &project,
                    Capability::Edit,
                    &adapters,
                )
            {
                drop(lock);
                return Err(e.to_string());
            }
            let opened = match cadet_sources::open_remote_with_adapters(reg, &project, &adapters) {
                Ok(opened) => opened,
                Err(e) => {
                    drop(lock);
                    return Err(e.to_string());
                }
            };
            crate::collect_notes(&opened.warnings, stderr);
            let backend = opened.backend;
            let loaded = backend.load_project_toml();
            crate::collect_remote_warnings(backend.as_ref(), stderr);
            let (src, version) = match loaded {
                Ok(pair) => pair,
                Err(e) => {
                    drop(lock);
                    return Err(crate::project_error(&project, e).to_string());
                }
            };
            let display = project.config_display();
            (
                src,
                WorkflowSource::Remote {
                    backend,
                    version,
                    display,
                },
            )
        }
        BackendKind::Markdown | BackendKind::LocalDb => {
            let path = project
                .config_path()
                .ok_or_else(|| format!("project `{}` has no config path", project.id))?;
            let src = project
                .read_config()
                .map_err(|e| format!("could not read {}: {e}", path.display()))?;
            (src, WorkflowSource::Local(path))
        }
    };
    let display = match &source {
        WorkflowSource::Local(path) => path.display().to_string(),
        WorkflowSource::Remote { display, .. } => display.clone(),
    };
    let doc: toml_edit::DocumentMut = src
        .parse()
        .map_err(|e| format!("{display} is not valid TOML: {e}"))?;
    let item = doc
        .get("workflow")
        .ok_or_else(|| format!("{display} has no [workflow] table"))?;
    let workflow = Workflow::from_toml_item(item).map_err(|e| e.to_string())?;
    let priorities = match doc.get("priorities") {
        Some(item) => Priorities::from_toml_item(item)
            .map_err(|e| format!("{display} is not a valid project config: {e}"))?,
        None => Priorities::default(),
    };
    Ok(WorkflowFile {
        lock,
        project,
        migrations_dir: reg.root.join("migrations"),
        source,
        doc,
        workflow,
        priorities,
    })
}

/// Validates twice on purpose: once as a workflow, then once as a whole
/// config by reparsing the rendered document. The second catches anything the
/// first cannot see — and it runs before the write, so a rejected edit leaves
/// the file exactly as it was.
fn write_workflow(f: &mut WorkflowFile, wf: &Workflow) -> Result<(), String> {
    wf.validate().map_err(|e| e.to_string())?;
    if !f.doc.get("workflow").is_some_and(|w| w.is_table()) {
        f.doc["workflow"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    wf.write_into(
        f.doc["workflow"]
            .as_table_mut()
            .expect("just ensured a table"),
    );
    let body = f.doc.to_string();
    let display = f.display();
    ProjectConfig::parse(&body)
        .map_err(|e| format!("that edit would make {display} invalid: {e}"))?;
    match &mut f.source {
        WorkflowSource::Local(path) => {
            cadet_app::check_no_open_prefix_migration_in(&f.migrations_dir, &f.project.id)
                .map_err(|e| e.to_string())?;
            let place = f.project.place();
            let place = place.ok_or_else(|| format!("{} has no folder", path.display()))?;
            place
                .write_config(&body)
                .map_err(|e| not_written(&place.config, &e))?;
        }
        WorkflowSource::Remote {
            backend, version, ..
        } => {
            let new_version =
                backend
                    .save_project_toml(&body, Some(*version))
                    .map_err(|e| match e {
                        BackendError::RevisionMismatch => {
                            "remote project config changed concurrently — retry the command"
                                .to_string()
                        }
                        other => other.to_string(),
                    })?;
            *version = new_version;
        }
    }
    f.workflow = wf.clone();
    Ok(())
}

fn write_priorities(f: &mut WorkflowFile, priorities: &Priorities) -> Result<(), String> {
    priorities.validate().map_err(|e| e.to_string())?;
    let mut doc = f.doc.clone();
    if !priorities.is_default() || doc.contains_key("priorities") {
        if !doc.get("priorities").is_some_and(|p| p.is_table()) {
            doc["priorities"] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        priorities.write_into(
            doc["priorities"]
                .as_table_mut()
                .expect("just ensured a table"),
        );
    }
    let body = doc.to_string();
    let display = f.display();
    ProjectConfig::parse(&body)
        .map_err(|e| format!("that edit would make {display} invalid: {e}"))?;
    match &mut f.source {
        WorkflowSource::Local(path) => {
            cadet_app::check_no_open_prefix_migration_in(&f.migrations_dir, &f.project.id)
                .map_err(|e| e.to_string())?;
            let place = f.project.place();
            let place = place.ok_or_else(|| format!("{} has no folder", path.display()))?;
            place
                .write_config(&body)
                .map_err(|e| not_written(&place.config, &e))?;
        }
        WorkflowSource::Remote {
            backend, version, ..
        } => {
            let new_version =
                backend
                    .save_project_toml(&body, Some(*version))
                    .map_err(|e| match e {
                        BackendError::RevisionMismatch => {
                            "remote project config changed concurrently — retry the command"
                                .to_string()
                        }
                        other => other.to_string(),
                    })?;
            *version = new_version;
        }
    }
    f.doc = doc;
    f.priorities = priorities.clone();
    Ok(())
}

fn known_priorities(priorities: &Priorities) -> String {
    priorities
        .values
        .iter()
        .map(|v| crate::terminal_safe(v))
        .collect::<Vec<_>>()
        .join(", ")
}

fn known_states(wf: &Workflow) -> String {
    wf.states
        .iter()
        .map(|s| crate::terminal_safe(s))
        .collect::<Vec<_>>()
        .join(", ")
}

fn open_workflow_app(
    reg: &Registry,
    f: &WorkflowFile,
    stderr: &mut Vec<String>,
) -> Result<cadet_app::App, String> {
    let remote = match &f.source {
        WorkflowSource::Remote { backend, .. } => backend.clone_backend(),
        WorkflowSource::Local(_) => None,
    };
    crate::open_app_with_remote(reg, &f.project, &f.lock, remote, stderr).map_err(|e| e.to_string())
}

/// The tasks currently in `state`, with a fresh index behind them. The
/// callers rewrite the workflow around what this returns, so a listing short
/// by a held row would strand that task in a state nothing declares.
fn tasks_in(
    reg: &Registry,
    f: &WorkflowFile,
    state: &str,
    stderr: &mut Vec<String>,
) -> Result<Vec<TaskKey>, String> {
    let app = open_workflow_app(reg, f, stderr)?;
    let report = app
        .reconcile(crate::jiff_now_ms())
        .map_err(|e| e.to_string())?;
    crate::collect_warnings(&app, stderr);
    if report.held_from_list > 0 {
        return Err(format!(
            "{} task(s) are held back from the list, so the tasks in `{state}` cannot be \
             enumerated — resolve the duplicate key(s) above first and run this again",
            report.held_from_list
        ));
    }
    // A rejected scan reports no holds at all, so the count above cannot
    // speak for a listing this pass never assembled.
    if report.scan_rejected.is_some() || report.incomplete_scan {
        let status = if report.scan_rejected.is_some() {
            "was rejected"
        } else {
            "is incomplete"
        };
        return Err(format!(
            "the scan {status}, so the tasks in `{state}` cannot be enumerated — fix the \
             unreadable file(s) named above and run this again"
        ));
    }
    let filter = TaskFilter {
        states: vec![state.to_string()],
        ..Default::default()
    };
    Ok(app
        .list_filtered(true, &filter)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|s| s.key)
        .collect())
}

fn move_them(
    reg: &Registry,
    f: &WorkflowFile,
    keys: &[TaskKey],
    to: &str,
    stdout: &mut String,
    stderr: &mut Vec<String>,
) -> Result<(), String> {
    let app = open_workflow_app(reg, f, stderr)?;
    let _warnings = crate::CollectWarnings(&app, stderr);
    let moved = app.move_tasks(keys, to).map_err(|e| e.to_string())?;
    crate::output::push_line(
        stdout,
        format_args!("moved {moved} task(s) to `{}`", crate::terminal_safe(to)),
    );
    Ok(())
}

fn state_cmd(reg: &mut Registry, cmd: StateCmd) -> Result<(), String> {
    match cmd {
        StateCmd::Ls { id } => {
            let mut stderr = Vec::new();
            let f = match read_workflow(reg, id.as_deref(), false, &mut stderr) {
                Ok(f) => f,
                Err(e) => {
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };
            let mut out = String::new();
            for s in &f.workflow.states {
                let safe = crate::terminal_safe(s);
                let mut notes = vec![];
                if *s == f.workflow.initial {
                    notes.push("initial");
                }
                if f.workflow.terminal.contains(s) {
                    notes.push("terminal");
                }
                match notes.is_empty() {
                    true => crate::output::push_line(&mut out, format_args!("{safe}")),
                    false => crate::output::push_line(
                        &mut out,
                        format_args!("{safe}  ({})", notes.join(", ")),
                    ),
                }
            }
            drop(f);
            crate::output::write_stderr_lines(&stderr);
            crate::output::write_stdout(&out)
                .map_err(|e| crate::output::stdout_write_error(e, None).to_string())
        }
        StateCmd::SetDefault { id } => {
            let mut stderr = Vec::new();
            let f = match read_workflow(reg, id.as_deref(), false, &mut stderr) {
                Ok(f) => f,
                Err(e) => {
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };
            let project_id = f.project.id.clone();
            let workflow = f.workflow.clone();
            drop(f);
            crate::output::write_stderr_lines(&stderr);
            reg.update(|reg| {
                reg.workflow = Some(workflow.clone());
                Ok(())
            })?;
            crate::output::write_stdout_line(&format!(
                "new projects will use `{}`'s workflow: {}",
                crate::terminal_safe(&project_id),
                known_states(&workflow)
            ))
            .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
        }
        StateCmd::Add {
            state,
            id,
            after,
            before,
            terminal,
        } => {
            let mut stderr = Vec::new();
            let mut f = match read_workflow(reg, id.as_deref(), true, &mut stderr) {
                Ok(f) => f,
                Err(e) => {
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };
            let mut wf = f.workflow.clone();
            if wf.states.contains(&state) {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(format!("`{state}` is already a state"));
            }
            let anchor = after.as_ref().or(before.as_ref());
            let at = match anchor {
                None => wf.states.len(),
                Some(a) => {
                    let i = match wf.states.iter().position(|s| s == a) {
                        Some(i) => i,
                        None => {
                            drop(f);
                            crate::output::write_stderr_lines(&stderr);
                            return Err(format!(
                                "unknown state `{a}` — declared state(s): {}",
                                known_states(&wf)
                            ));
                        }
                    };
                    if after.is_some() { i + 1 } else { i }
                }
            };
            wf.states.insert(at, state.clone());
            if terminal {
                wf.terminal.push(state.clone());
            }
            if let Err(e) = write_workflow(&mut f, &wf) {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(e);
            }
            drop(f);
            crate::output::write_stderr_lines(&stderr);
            crate::output::write_stdout_line(&format!(
                "added `{}` — states are now: {}",
                crate::terminal_safe(&state),
                known_states(&wf)
            ))
            .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
        }
        StateCmd::Rm {
            state,
            id,
            mut move_to,
        } => loop {
            let mut stderr = Vec::new();
            let mut f = match read_workflow(reg, id.as_deref(), true, &mut stderr) {
                Ok(f) => f,
                Err(e) => {
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };
            let mut wf = f.workflow.clone();
            if !wf.states.contains(&state) {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(format!(
                    "unknown state `{state}` — declared state(s): {}",
                    known_states(&wf)
                ));
            }
            if wf.initial == state {
                let display = f.display();
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(format!(
                    "`{state}` is where new tasks start — set another `initial` in {display} first"
                ));
            }
            if wf.states.len() == 1 {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err("a workflow needs at least one state".to_string());
            }
            let mut stdout = String::new();
            let holders = match tasks_in(reg, &f, &state, &mut stderr) {
                Ok(h) => h,
                Err(e) => {
                    drop(f);
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };
            if !holders.is_empty() {
                if move_to.is_none() && prompt::is_interactive() {
                    drop(f);
                    crate::output::write_stderr_lines(&stderr);
                    move_to = Some(resolve_destination(&wf, &state, None, holders.len())?);
                    continue;
                }
                let dest = match resolve_destination(&wf, &state, move_to, holders.len()) {
                    Ok(d) => d,
                    Err(e) => {
                        drop(f);
                        crate::output::write_stderr_lines(&stderr);
                        return Err(e);
                    }
                };
                if let Err(err) = move_them(reg, &f, &holders, &dest, &mut stdout, &mut stderr) {
                    drop(f);
                    crate::output::write_stderr_lines(&stderr);
                    return Err(err);
                }
            }
            wf.states.retain(|s| *s != state);
            wf.terminal.retain(|s| *s != state);
            wf.transitions.remove(&state);
            for allowed in wf.transitions.values_mut() {
                allowed.retain(|s| *s != state);
            }
            if let Err(err) = write_workflow(&mut f, &wf) {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                if let Err(out_err) = crate::output::write_stdout(&stdout) {
                    crate::output::write_stderr_line(&format!(
                        "error: {}",
                        crate::output::stdout_write_error(
                            out_err,
                            crate::output::SAVED.filter(|_| !stdout.is_empty())
                        )
                    ));
                }
                return Err(err);
            }
            drop(f);
            crate::output::write_stderr_lines(&stderr);
            crate::output::push_line(
                &mut stdout,
                format_args!(
                    "removed `{}` — states are now: {}",
                    crate::terminal_safe(&state),
                    known_states(&wf)
                ),
            );
            crate::output::write_stdout(&stdout).map_err(|e| {
                crate::output::stdout_write_error(e, crate::output::SAVED).to_string()
            })?;
            break Ok(());
        },
        StateCmd::Rename { from, to, id } => {
            let mut stderr = Vec::new();
            let mut f = match read_workflow(reg, id.as_deref(), true, &mut stderr) {
                Ok(f) => f,
                Err(e) => {
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };
            if !f.workflow.states.contains(&from) {
                let states = known_states(&f.workflow);
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(format!(
                    "unknown state `{from}` — declared state(s): {states}"
                ));
            }
            if f.workflow.states.contains(&to) {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(format!(
                    "`{to}` already exists — use `cadet project state rm {from} --move-to {to}` to merge them"
                ));
            }
            // Enumerated before the widened workflow lands, or a refusal here
            // leaves `to` declared and defeats the retry it asks for.
            let holders = match tasks_in(reg, &f, &from, &mut stderr) {
                Ok(h) => h,
                Err(e) => {
                    drop(f);
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };

            let app = match open_workflow_app(reg, &f, &mut stderr) {
                Ok(a) => a,
                Err(e) => {
                    drop(f);
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };
            if let Err(e) = app.check_can_move(&holders, &to) {
                drop(app);
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(e.to_string());
            }
            drop(app);

            // The new name is declared before any task moves into it, because
            // a move into an undeclared state is exactly what strands tasks.
            // That leaves both names declared for the duration of the move; if
            // the move fails, the extra state is visible and removable rather
            // than a set of tasks nothing can touch.
            let mut widened = f.workflow.clone();
            let at = widened
                .states
                .iter()
                .position(|s| *s == from)
                .expect("checked above");
            widened.states.insert(at + 1, to.clone());
            if widened.terminal.contains(&from) {
                widened.terminal.push(to.clone());
            }
            if let Err(e) = write_workflow(&mut f, &widened) {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(e);
            }

            let mut stdout = String::new();
            if !holders.is_empty()
                && let Err(e) = move_them(reg, &f, &holders, &to, &mut stdout, &mut stderr)
            {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(format!(
                    "{e} — `{to}` is now declared alongside `{from}`; finish with `cadet project state rm {from} --move-to {to}`"
                ));
            }

            let mut wf = widened;
            wf.states.retain(|s| *s != from);
            wf.terminal.retain(|s| *s != from);
            if wf.initial == from {
                wf.initial = to.clone();
            }
            if let Some(allowed) = wf.transitions.remove(&from) {
                wf.transitions.insert(to.clone(), allowed);
            }
            for allowed in wf.transitions.values_mut() {
                for s in allowed.iter_mut() {
                    if *s == from {
                        *s = to.clone();
                    }
                }
            }
            if let Err(e) = write_workflow(&mut f, &wf) {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                if let Err(out_err) = crate::output::write_stdout(&stdout) {
                    crate::output::write_stderr_line(&format!(
                        "error: {}",
                        crate::output::stdout_write_error(
                            out_err,
                            crate::output::SAVED.filter(|_| !stdout.is_empty())
                        )
                    ));
                }
                return Err(format!(
                    "{e} — `{to}` is now declared alongside `{from}`; finish with `cadet project state rm {from} --move-to {to}`"
                ));
            }
            drop(f);
            crate::output::write_stderr_lines(&stderr);
            crate::output::push_line(
                &mut stdout,
                format_args!(
                    "renamed `{}` to `{}`",
                    crate::terminal_safe(&from),
                    crate::terminal_safe(&to)
                ),
            );
            crate::output::write_stdout(&stdout)
                .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
        }
    }
}

/// Where tasks go when their state is removed. `--move-to` answers it
/// outright; otherwise a terminal prompts and a script gets a message naming
/// the flag. Never guesses — picking a state for someone silently rewrites
/// their tasks.
fn resolve_destination(
    wf: &Workflow,
    removing: &str,
    move_to: Option<String>,
    count: usize,
) -> Result<String, String> {
    let candidates: Vec<&str> = wf
        .states
        .iter()
        .map(String::as_str)
        .filter(|s| *s != removing)
        .collect();
    let dest = match move_to {
        Some(d) => d,
        None if prompt::is_interactive() => {
            crate::output::write_stdout_line(&format!(
                "{count} task(s) are in `{}`. Move them to which state? ({})",
                crate::terminal_safe(removing),
                candidates
                    .iter()
                    .map(|c| crate::terminal_safe(c))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
            .map_err(|e| crate::output::stdout_write_error(e, None).to_string())?;
            prompt::ask("state", candidates.first().copied()).map_err(|e| e.to_string())?
        }
        None => {
            return Err(format!(
                "{count} task(s) are still in `{removing}` — pass --move-to <state> ({})",
                candidates.join(", ")
            ));
        }
    };
    if !candidates.contains(&dest.as_str()) {
        return Err(format!(
            "unknown state `{dest}` — declared state(s): {}",
            candidates.join(", ")
        ));
    }
    Ok(dest)
}

fn tasks_with_priority(
    reg: &Registry,
    f: &WorkflowFile,
    priority: &str,
    stderr: &mut Vec<String>,
) -> Result<(cadet_app::App, Vec<TaskKey>), String> {
    let app = open_workflow_app(reg, f, stderr)?;
    let report = app
        .reconcile(crate::jiff_now_ms())
        .map_err(|e| e.to_string())?;
    crate::collect_warnings(&app, stderr);
    if report.held_from_list > 0 {
        return Err(format!(
            "{} task(s) are held back from the list, so the tasks with priority `{priority}` \
             cannot be enumerated — resolve the duplicate key(s) above first and run this again",
            report.held_from_list
        ));
    }
    if report.scan_rejected.is_some() || report.incomplete_scan {
        let status = if report.scan_rejected.is_some() {
            "was rejected"
        } else {
            "is incomplete"
        };
        return Err(format!(
            "the scan {status}, so the tasks with priority `{priority}` cannot be \
             enumerated — fix the unreadable file(s) named above and run this again"
        ));
    }
    let target = Priority::from(priority);
    let filter = TaskFilter {
        priority: Some(target.clone()),
        ..Default::default()
    };
    let listed = app
        .list_filtered(true, &filter)
        .map_err(|e| e.to_string())?;
    let mut keys = Vec::new();
    for summary in listed {
        let Some(uid) = cadet_core::TaskUid::parse(&summary.uid) else {
            continue;
        };
        if app
            .task_holds_raw_priority(&uid, &target)
            .map_err(|e| e.to_string())?
        {
            keys.push(summary.key);
        }
    }
    Ok((app, keys))
}

fn update_task_priorities(
    app: &cadet_app::App,
    keys: &[TaskKey],
    from: &str,
    to: &str,
    stdout: &mut String,
    stderr: &mut Vec<String>,
) -> Result<(), String> {
    let _warnings = crate::CollectWarnings(app, stderr);
    let moved = app
        .change_priorities(keys, &Priority::from(from), &Priority::from(to))
        .map_err(|e| e.to_string())?;
    if moved > 0 {
        crate::output::push_line(
            stdout,
            format_args!(
                "moved {moved} task(s) to priority `{}`",
                crate::terminal_safe(to)
            ),
        );
    }
    Ok(())
}

fn shell_arg(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '+'))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn rename_recovery_advice(from: &str, to: &str, is_default: bool) -> String {
    let from_arg = shell_arg(from);
    let to_arg = shell_arg(to);
    if is_default {
        format!(
            "`{to}` is now declared alongside `{from}`; finish with `cadet project priority set-default {to_arg}` and `cadet project priority rm {from_arg} --move-to {to_arg}`"
        )
    } else {
        format!(
            "`{to}` is now declared alongside `{from}`; finish with `cadet project priority rm {from_arg} --move-to {to_arg}`"
        )
    }
}

fn resolve_priority_destination(
    priorities: &Priorities,
    removing: &str,
    move_to: Option<String>,
    count: usize,
) -> Result<String, String> {
    let candidates: Vec<&str> = priorities
        .values
        .iter()
        .map(String::as_str)
        .filter(|v| !Priorities::eq_name(v, removing))
        .collect();
    let dest = match move_to {
        Some(d) => d,
        None if prompt::is_interactive() => {
            crate::output::write_stdout_line(&format!(
                "{count} task(s) have priority `{}`. Move them to which priority? ({})",
                crate::terminal_safe(removing),
                candidates
                    .iter()
                    .map(|c| crate::terminal_safe(c))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
            .map_err(|e| crate::output::stdout_write_error(e, None).to_string())?;
            prompt::ask("priority", candidates.first().copied()).map_err(|e| e.to_string())?
        }
        None => {
            return Err(format!(
                "{count} task(s) still have priority `{removing}` — pass --move-to <priority> ({})",
                candidates.join(", ")
            ));
        }
    };
    candidates
        .iter()
        .find(|c| Priorities::eq_name(c, &dest))
        .map(|c| (*c).to_string())
        .ok_or_else(|| {
            format!(
                "unknown priority `{dest}` — declared priority value(s): {}",
                candidates.join(", ")
            )
        })
}

fn priority_cmd(reg: &Registry, cmd: PriorityCmd) -> Result<(), String> {
    match cmd {
        PriorityCmd::Ls { id } => {
            let mut stderr = Vec::new();
            let f = match read_workflow(reg, id.as_deref(), false, &mut stderr) {
                Ok(f) => f,
                Err(e) => {
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };
            let mut out = String::new();
            for v in &f.priorities.values {
                let safe = crate::terminal_safe(v);
                if *v == f.priorities.default {
                    crate::output::push_line(&mut out, format_args!("{safe}  (default)"));
                } else {
                    crate::output::push_line(&mut out, format_args!("{safe}"));
                }
            }
            drop(f);
            crate::output::write_stderr_lines(&stderr);
            crate::output::write_stdout(&out)
                .map_err(|e| crate::output::stdout_write_error(e, None).to_string())
        }
        PriorityCmd::SetDefault { value, id } => {
            let mut stderr = Vec::new();
            let mut f = match read_workflow(reg, id.as_deref(), true, &mut stderr) {
                Ok(f) => f,
                Err(e) => {
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };
            let Some(canonical) = f.priorities.resolve(&value).map(|p| p.as_str().to_string())
            else {
                let declared = known_priorities(&f.priorities);
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(format!(
                    "unknown priority `{value}` — declared priority value(s): {declared}"
                ));
            };
            let mut next = f.priorities.clone();
            next.default = canonical.clone();
            if let Err(e) = write_priorities(&mut f, &next) {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(e);
            }
            let project_id = f.project.id.clone();
            drop(f);
            crate::output::write_stderr_lines(&stderr);
            crate::output::write_stdout_line(&format!(
                "default priority for `{}` is now `{}`",
                crate::terminal_safe(&project_id),
                crate::terminal_safe(&canonical),
            ))
            .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
        }
        PriorityCmd::Add {
            priority,
            id,
            after,
            before,
        } => {
            let mut stderr = Vec::new();
            let mut f = match read_workflow(reg, id.as_deref(), true, &mut stderr) {
                Ok(f) => f,
                Err(e) => {
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };
            let mut next = f.priorities.clone();
            if let Some(existing) = next.resolve(&priority) {
                let existing = existing.to_string();
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                if existing == priority {
                    return Err(format!("`{priority}` is already a priority"));
                }
                return Err(format!(
                    "`{priority}` is already a priority (declared as `{existing}`)"
                ));
            }
            let anchor = after.as_ref().or(before.as_ref());
            let at = match anchor {
                None => next.values.len(),
                Some(a) => {
                    let Some(i) = next.position_ignore_case(a) else {
                        let declared = known_priorities(&next);
                        drop(f);
                        crate::output::write_stderr_lines(&stderr);
                        return Err(format!(
                            "unknown priority `{a}` — declared priority value(s): {declared}"
                        ));
                    };
                    if after.is_some() { i + 1 } else { i }
                }
            };
            next.values.insert(at, priority.clone());
            if let Err(e) = write_priorities(&mut f, &next) {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(e);
            }
            drop(f);
            crate::output::write_stderr_lines(&stderr);
            crate::output::write_stdout_line(&format!(
                "added `{}` — priorities are now: {}",
                crate::terminal_safe(&priority),
                known_priorities(&next)
            ))
            .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
        }
        PriorityCmd::Rm {
            priority,
            id,
            mut move_to,
        } => loop {
            let mut stderr = Vec::new();
            let mut f = match read_workflow(reg, id.as_deref(), true, &mut stderr) {
                Ok(f) => f,
                Err(e) => {
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };
            let mut next = f.priorities.clone();
            let Some(canonical) = next.resolve(&priority).map(|p| p.as_str().to_string()) else {
                let declared = known_priorities(&next);
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(format!(
                    "unknown priority `{priority}` — declared priority value(s): {declared}"
                ));
            };
            if Priorities::eq_name(&next.default, &canonical) {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(format!(
                    "`{canonical}` is this project's default priority — run `cadet project priority set-default <value>` first"
                ));
            }
            let mut stdout = String::new();
            let (app, holders) = match tasks_with_priority(reg, &f, &canonical, &mut stderr) {
                Ok(h) => h,
                Err(e) => {
                    drop(f);
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };
            if !holders.is_empty() {
                if move_to.is_none() && prompt::is_interactive() {
                    drop(app);
                    drop(f);
                    crate::output::write_stderr_lines(&stderr);
                    move_to = Some(resolve_priority_destination(
                        &next,
                        &canonical,
                        None,
                        holders.len(),
                    )?);
                    continue;
                }
                let dest =
                    match resolve_priority_destination(&next, &canonical, move_to, holders.len()) {
                        Ok(d) => d,
                        Err(e) => {
                            drop(app);
                            drop(f);
                            crate::output::write_stderr_lines(&stderr);
                            return Err(e);
                        }
                    };
                if let Err(err) = update_task_priorities(
                    &app,
                    &holders,
                    &canonical,
                    &dest,
                    &mut stdout,
                    &mut stderr,
                ) {
                    drop(app);
                    drop(f);
                    crate::output::write_stderr_lines(&stderr);
                    return Err(err);
                }
            }
            drop(app);
            next.values.retain(|v| v != &canonical);
            if let Err(err) = write_priorities(&mut f, &next) {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                if let Err(out_err) = crate::output::write_stdout(&stdout) {
                    crate::output::write_stderr_line(&format!(
                        "error: {}",
                        crate::output::stdout_write_error(
                            out_err,
                            crate::output::SAVED.filter(|_| !stdout.is_empty())
                        )
                    ));
                }
                return Err(err);
            }
            drop(f);
            crate::output::write_stderr_lines(&stderr);
            crate::output::push_line(
                &mut stdout,
                format_args!(
                    "removed `{}` — priorities are now: {}",
                    crate::terminal_safe(&canonical),
                    known_priorities(&next)
                ),
            );
            crate::output::write_stdout(&stdout).map_err(|e| {
                crate::output::stdout_write_error(e, crate::output::SAVED).to_string()
            })?;
            break Ok(());
        },
        PriorityCmd::Rename { from, to, id } => {
            let mut stderr = Vec::new();
            let mut f = match read_workflow(reg, id.as_deref(), true, &mut stderr) {
                Ok(f) => f,
                Err(e) => {
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };
            let Some(canonical_from) = f.priorities.resolve(&from).map(|p| p.as_str().to_string())
            else {
                let declared = known_priorities(&f.priorities);
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(format!(
                    "unknown priority `{from}` — declared priority value(s): {declared}"
                ));
            };
            let case_only = Priorities::eq_name(&to, &canonical_from);
            if case_only && to == canonical_from {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(format!("`{to}` already exists"));
            }
            if !case_only && let Some(existing) = f.priorities.resolve(&to) {
                let existing = existing.to_string();
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(format!(
                    "`{existing}` already exists — use `cadet project priority rm {canonical_from} --move-to {existing}` to merge them"
                ));
            }
            let renaming_default = Priorities::eq_name(&f.priorities.default, &canonical_from);
            let mut final_priorities = f.priorities.clone();
            let at = final_priorities
                .values
                .iter()
                .position(|v| v == &canonical_from)
                .expect("checked above");
            final_priorities.values[at] = to.clone();
            if renaming_default {
                final_priorities.default = to.clone();
            }
            if let Err(e) = final_priorities.validate() {
                drop(f);
                crate::output::write_stderr_lines(&stderr);
                return Err(e.to_string());
            }

            let (app, holders) = match tasks_with_priority(reg, &f, &canonical_from, &mut stderr) {
                Ok(h) => h,
                Err(e) => {
                    drop(f);
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
            };

            let mut stdout = String::new();
            let is_remote = matches!(f.source, WorkflowSource::Remote { .. });
            if case_only {
                if let Err(e) = write_priorities(&mut f, &final_priorities) {
                    drop(app);
                    drop(f);
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
                if !is_remote && !holders.is_empty() {
                    // Reopen local app so it reads the updated project config.
                    drop(app);
                    let updated_app = match open_workflow_app(reg, &f, &mut stderr) {
                        Ok(a) => a,
                        Err(e) => {
                            drop(f);
                            crate::output::write_stderr_lines(&stderr);
                            return Err(format!(
                                "{e} — `{to}` is now declared in the project config, but tasks still hold `{canonical_from}`"
                            ));
                        }
                    };
                    if let Err(e) = update_task_priorities(
                        &updated_app,
                        &holders,
                        &canonical_from,
                        &to,
                        &mut stdout,
                        &mut stderr,
                    ) {
                        drop(updated_app);
                        drop(f);
                        crate::output::write_stderr_lines(&stderr);
                        return Err(format!(
                            "{e} — `{to}` is now declared in the project config, but some tasks still hold `{canonical_from}`"
                        ));
                    }
                } else {
                    drop(app);
                }
            } else {
                drop(app);
                let mut widened = f.priorities.clone();
                widened.values.insert(at + 1, to.clone());
                if let Err(e) = write_priorities(&mut f, &widened) {
                    drop(f);
                    crate::output::write_stderr_lines(&stderr);
                    return Err(e);
                }
                let advice = rename_recovery_advice(&canonical_from, &to, renaming_default);
                if !holders.is_empty() {
                    let widened_app = match open_workflow_app(reg, &f, &mut stderr) {
                        Ok(a) => a,
                        Err(e) => {
                            drop(f);
                            crate::output::write_stderr_lines(&stderr);
                            return Err(format!("{e} — {advice}"));
                        }
                    };
                    if let Err(e) = update_task_priorities(
                        &widened_app,
                        &holders,
                        &canonical_from,
                        &to,
                        &mut stdout,
                        &mut stderr,
                    ) {
                        drop(widened_app);
                        drop(f);
                        crate::output::write_stderr_lines(&stderr);
                        return Err(format!("{e} — {advice}"));
                    }
                }
                if let Err(e) = write_priorities(&mut f, &final_priorities) {
                    drop(f);
                    crate::output::write_stderr_lines(&stderr);
                    if let Err(out_err) = crate::output::write_stdout(&stdout) {
                        crate::output::write_stderr_line(&format!(
                            "error: {}",
                            crate::output::stdout_write_error(
                                out_err,
                                crate::output::SAVED.filter(|_| !stdout.is_empty())
                            )
                        ));
                    }
                    return Err(format!("{e} — {advice}"));
                }
            }
            drop(f);
            crate::output::write_stderr_lines(&stderr);
            crate::output::push_line(
                &mut stdout,
                format_args!(
                    "renamed `{}` to `{}`",
                    crate::terminal_safe(&canonical_from),
                    crate::terminal_safe(&to),
                ),
            );
            crate::output::write_stdout(&stdout)
                .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
        }
    }
}

pub fn run(cmd: ProjectCmd, mut reg: Registry) -> Result<(), String> {
    match cmd {
        ProjectCmd::State { cmd } => state_cmd(&mut reg, cmd),
        ProjectCmd::Priority { cmd } => priority_cmd(&reg, cmd),
        ProjectCmd::Prefix { cmd } => prefix_cmd(&reg, cmd),
        ProjectCmd::Ls => list(&reg),
        ProjectCmd::Dirs { id, add, rm } => dirs_cmd(&mut reg, &id, &add, &rm),
        ProjectCmd::Which => which(&reg),
        ProjectCmd::Root { path } => match path {
            None => {
                let line = match reg.project_root() {
                    Some(p) => p.display().to_string(),
                    None => "(not set) — pass a path to set it".to_string(),
                };
                crate::output::write_stdout_line(&line)
                    .map_err(|e| crate::output::stdout_write_error(e, None).to_string())
            }
            Some(p) => {
                let resolved = resolve_path(&p)?;
                reg.update(|reg| {
                    reg.set_project_root(resolved.clone());
                    Ok(())
                })?;
                crate::output::write_stdout_line(&format!(
                    "project root set to {}",
                    resolved.display()
                ))
                .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
            }
        },
        ProjectCmd::Use { id } => {
            if crate::find_project(&reg, &id)?.is_none() {
                return Err(unknown_project(&reg, &id));
            }
            reg.update(|reg| reg.set_default(&id))?;
            crate::output::write_stdout_line(&format!("default project is now `{id}`"))
                .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
        }
        ProjectCmd::Rm { id } if reg.split_source_id(&id).is_some() => {
            check_no_open_transfers_for_project_rm(&reg.root, &id)?;
            let default = reg.default.clone();
            let adapters = crate::adapters();
            cadet_sources::forget_project_with_adapters(
                &mut reg,
                &id,
                &adapters,
                crate::announce_wait,
            )
            .map_err(|e| e.to_string())?;
            let moved = match &reg.default {
                _ if reg.default == default => String::new(),
                Some(new_default) => format!("; default project is now `{new_default}`"),
                None => "; no default project is set".to_string(),
            };
            crate::output::write_stdout_line(&format!(
                "forgot project `{id}` — its remote data was not touched{moved}"
            ))
            .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
        }
        ProjectCmd::Rm { id } => {
            check_no_open_transfers_for_project_rm(&reg.root, &id)?;
            cadet_app::check_no_open_prefix_migration_in(&reg.root.join("migrations"), &id)
                .map_err(|e| e.to_string())?;
            let lock = reg
                .find(&id)
                .map(|project| crate::lock_project(&reg, project))
                .transpose()
                .map_err(|e| e.to_string())?;
            check_no_open_transfers_for_project_rm(&reg.root, &id)?;
            cadet_app::check_no_open_prefix_migration_in(&reg.root.join("migrations"), &id)
                .map_err(|e| e.to_string())?;
            let removed_backend = reg.find(&id).map(|p| p.backend);
            if removed_backend.is_none() {
                return Err(unknown_project(&reg, &id));
            }
            if reg.index_path().exists() {
                let index = SqliteIndex::open(&reg.index_path()).map_err(|e| e.to_string())?;
                index.purge_project(&id).map_err(|e| e.to_string())?;
            }
            let was_default = reg.update(|reg| {
                let was_default = reg.default.as_deref() == Some(id.as_str());
                let was_remote = reg
                    .find(&id)
                    .is_some_and(|p| p.backend == BackendKind::Remote);
                if !reg.remove_project(&id) {
                    return Err(unknown_project(reg, &id));
                }
                if was_remote {
                    cadet_sources::outbox::clear_explicit_project_active_target(&reg.root, &id)
                        .map_err(|e| e.to_string())?;
                }
                credentials::remove_project_token(&reg.root, &id)?;
                Ok(was_default)
            })?;
            drop(lock);
            let untouched = if removed_backend == Some(BackendKind::Remote) {
                "its remote data was not touched"
            } else {
                "its files were not touched"
            };
            let line = if !was_default {
                format!("forgot project `{id}` — {untouched}")
            } else {
                match &reg.default {
                    Some(new_default) => format!(
                        "forgot project `{id}` — {untouched}; default project is now `{new_default}`"
                    ),
                    None => {
                        format!("forgot project `{id}` — {untouched}; no default project is set")
                    }
                }
            };
            crate::output::write_stdout_line(&line)
                .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
        }
        ProjectCmd::Add {
            id,
            backend,
            path,
            url,
            remote_project,
            token,
            token_stdin,
            token_env,
            prefix,
            name,
            force,
            yes,
            dirs,
        } => add(
            &mut reg,
            NewProject {
                id,
                backend,
                path,
                url,
                remote_project,
                token,
                token_stdin,
                token_env,
                prefix,
                name,
                force,
                yes,
                dirs,
            },
        ),
    }
}

/// `ProjectCmd::Add`'s fields, bundled for `add` — one struct rather than
/// seven positional arguments, which is also what clippy's
/// `too_many_arguments` lint is for.
struct NewProject {
    id: String,
    backend: Option<BackendArg>,
    path: Option<String>,
    url: Option<String>,
    remote_project: Option<String>,
    token: Option<String>,
    token_stdin: bool,
    token_env: Option<String>,
    prefix: Option<String>,
    name: Option<String>,
    force: bool,
    yes: bool,
    dirs: Vec<String>,
}

fn check_no_open_transfers_for_project_rm(root: &Path, id: &str) -> Result<(), String> {
    let transfers_dir = root.join("transfers");
    let (open, malformed) =
        cadet_app::load_all_open_transfers(&transfers_dir).map_err(|e| e.to_string())?;
    if let Some((path, reason)) = malformed.first() {
        return Err(format!(
            "cannot remove project `{id}` while transfer intent `{path}` is unreadable ({reason})"
        ));
    }
    if let Some(intent) = open
        .iter()
        .find(|t| t.source_project == id || t.target_project == id)
    {
        if intent.stage == cadet_app::TransferStage::SourceRemoved {
            return Err(format!(
                "cannot remove project `{id}` while {}/{} has an unfinished transfer to `{}` — finish it with `{}`",
                intent.source_project,
                intent.source_key,
                intent.target_project,
                intent.resume_command(),
            ));
        }
        return Err(format!(
            "cannot remove project `{id}` while {}/{} has an unfinished transfer to `{}` — finish it with `{}`, cancel with `{}`, or if the target is gone use `{}`",
            intent.source_project,
            intent.source_key,
            intent.target_project,
            intent.resume_command(),
            intent.cancel_command(),
            intent.cancel_leave_copy_command(),
        ));
    }
    let (batches, malformed_batches) =
        cadet_app::load_open_transfer_batches(&transfers_dir).map_err(|e| e.to_string())?;
    if let Some((path, reason)) = malformed_batches
        .iter()
        .find(|(path, _)| cadet_app::malformed_batch_concerns_project(path, id))
    {
        return Err(cadet_app::format_malformed_batch_error(
            &format!("remove project `{id}`"),
            path,
            reason,
        ));
    }
    if let Some(batch) = batches
        .iter()
        .find(|b| b.source_project == id || b.target_project == id)
    {
        return Err(format!(
            "cannot remove project `{id}` while {}/{} has an unfinished transfer to `{}` — finish it with `{}` or cancel with `{}`",
            batch.source_project,
            batch.primary_key(),
            batch.target_project,
            batch.resume_command(),
            batch.cancel_command(),
        ));
    }
    Ok(())
}

fn unknown_project(reg: &Registry, id: &str) -> String {
    format!(
        "unknown project `{id}` — configured project(s): {}",
        crate::known_projects(reg)
    )
}

fn prefix_cmd(reg: &Registry, cmd: PrefixCmd) -> Result<(), String> {
    let cwd = std::env::current_dir().ok();
    match cmd {
        PrefixCmd::Show { id } => {
            let project = crate::dirmatch::resolve(reg, id.as_deref(), cwd.as_deref())?.project;
            let lock = crate::lock_project(reg, &project).map_err(|e| e.to_string())?;
            let mut stderr = Vec::new();
            let (cfg, open_migration) = match project.backend {
                BackendKind::Remote => {
                    let adapters = crate::adapters();
                    let opened = cadet_sources::open_remote_with_adapters(reg, &project, &adapters)
                        .map_err(|e| e.to_string())?;
                    crate::collect_notes(&opened.warnings, &mut stderr);
                    let cfg = opened.backend.load_project().map_err(|e| {
                        crate::collect_remote_warnings(opened.backend.as_ref(), &mut stderr);
                        crate::output::write_stderr_lines(&stderr);
                        crate::project_error(&project, e).to_string()
                    })?;
                    crate::collect_remote_warnings(opened.backend.as_ref(), &mut stderr);
                    (cfg, None)
                }
                BackendKind::Markdown | BackendKind::LocalDb => {
                    let (cfg, _) =
                        cadet_registry::load_project_config(&project).map_err(|e| e.to_string())?;
                    let open =
                        cadet_app::load_prefix_journal(&reg.root.join("migrations"), &project.id)
                            .map_err(|e| e.to_string())?
                            .and_then(|j| j.active);
                    (cfg, open)
                }
            };
            drop(lock);
            crate::output::write_stderr_lines(&stderr);
            let mut out = String::new();
            crate::output::push_line(
                &mut out,
                format_args!("prefix: {}", crate::terminal_safe(&cfg.prefix)),
            );
            if !cfg.prefix_aliases.is_empty() {
                let aliases: Vec<String> = cfg
                    .prefix_aliases
                    .iter()
                    .map(|a| crate::terminal_safe(a))
                    .collect();
                crate::output::push_line(&mut out, format_args!("aliases: {}", aliases.join(", ")));
            }
            if let Some(display) = reg.client_prefix(&project.id) {
                crate::output::push_line(
                    &mut out,
                    format_args!(
                        "display prefix (local override): {}",
                        crate::terminal_safe(display)
                    ),
                );
            }
            if let Some(active) = open_migration {
                crate::output::push_line(
                    &mut out,
                    format_args!(
                        "interrupted {}: {} -> {} ({}) — {}",
                        active.kind_label(),
                        crate::terminal_safe(&active.from_prefix),
                        crate::terminal_safe(&active.to_prefix),
                        active.stage.label(),
                        crate::terminal_safe(&active.recovery_hint()),
                    ),
                );
            }
            crate::output::write_stdout(&out)
                .map_err(|e| crate::output::stdout_write_error(e, None).to_string())
        }
        PrefixCmd::Rename { to, id } => {
            let project = crate::dirmatch::resolve(reg, id.as_deref(), cwd.as_deref())?.project;
            if project.source.is_some() {
                return Err(format!(
                    "cannot rename the prefix of remote source project `{}` — run `cadet project prefix rename` on the machine that hosts it; to change only how keys are shown on this machine, use `cadet source rename {} --prefix <prefix>`",
                    project.id, project.id
                ));
            }
            if project.backend == BackendKind::Remote {
                return Err(format!(
                    "cannot rename the prefix of remote project `{}` — run `cadet project prefix rename` on the machine that stores it",
                    project.id
                ));
            }
            let target_prefix = to.trim();
            cadet_core::validate_prefix(target_prefix).map_err(|e| e.to_string())?;
            let lock = crate::lock_project(reg, &project).map_err(|e| e.to_string())?;
            let (owner, unreadable) = prefix_owner(reg, &project.id, target_prefix);
            if let Some(other) = owner {
                let mut msg =
                    format!("prefix `{target_prefix}` is already used by project `{other}`");
                if let Some(hint) = source_rename_hint(reg, &other) {
                    msg.push_str(&format!(" — {hint}"));
                }
                return Err(msg);
            }
            let place = project
                .place()
                .ok_or_else(|| format!("project `{}` has no local path", project.id))?;
            place
                .check_config_writable()
                .map_err(|e| not_written(&place.config, &e))?;
            let config_path =
                (project.backend == BackendKind::Markdown).then(|| place.config.clone());
            let app = reg
                .open_local_app(&project, &lock)
                .map_err(|e| e.to_string())?;
            let report = app
                .rename_prefix(
                    target_prefix,
                    config_path.as_deref(),
                    || {
                        place
                            .read_config()
                            .map_err(|e| BackendError::Io(e.to_string()).into())
                    },
                    |body| {
                        place
                            .write_config(body)
                            .map_err(|e| BackendError::Io(e.to_string()).into())
                    },
                    crate::jiff_now_ms(),
                )
                .map_err(|e| e.to_string())?;
            let mut stderr = Vec::new();
            crate::collect_warnings(&app, &mut stderr);
            drop(app);
            drop(lock);
            crate::output::write_stderr_lines(&stderr);
            prefix_check_notes(reg, &unreadable, None, target_prefix, &project.id);
            let verb = if report.resumed {
                "resumed prefix rename"
            } else {
                "renamed prefix"
            };
            let line = format!(
                "{verb} for `{}`: {} -> {} ({} task(s) updated; old keys with `{}` remain usable as aliases)",
                crate::terminal_safe(&project.id),
                crate::terminal_safe(&report.from_prefix),
                crate::terminal_safe(&report.to_prefix),
                report.migrated,
                crate::terminal_safe(&report.from_prefix),
            );
            crate::output::write_stdout_line(&line)
                .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
        }
        PrefixCmd::Undo { id } => {
            let project = crate::dirmatch::resolve(reg, id.as_deref(), cwd.as_deref())?.project;
            if project.source.is_some() {
                return Err(format!(
                    "cannot undo a prefix rename on remote source project `{}` — run `cadet project prefix undo` on the machine that hosts it",
                    project.id
                ));
            }
            if project.backend == BackendKind::Remote {
                return Err(format!(
                    "cannot undo a prefix rename on remote project `{}` — run `cadet project prefix undo` on the machine that stores it",
                    project.id
                ));
            }
            let lock = crate::lock_project(reg, &project).map_err(|e| e.to_string())?;
            let place = project
                .place()
                .ok_or_else(|| format!("project `{}` has no local path", project.id))?;
            place
                .check_config_writable()
                .map_err(|e| not_written(&place.config, &e))?;
            let config_path =
                (project.backend == BackendKind::Markdown).then(|| place.config.clone());
            let app = reg
                .open_local_app(&project, &lock)
                .map_err(|e| e.to_string())?;
            let restored_prefix =
                if let Some(active) = app.open_prefix_migration().map_err(|e| e.to_string())? {
                    Some(if active.is_undo || active.rolling_back {
                        active.to_prefix
                    } else {
                        active.from_prefix
                    })
                } else {
                    app.last_completed_prefix_rename()
                        .map_err(|e| e.to_string())?
                        .map(|entry| entry.from_prefix)
                };
            let mut unreadable = Vec::new();
            if let Some(target_prefix) = restored_prefix.as_deref() {
                let (owner, check_unreadable) = prefix_owner(reg, &project.id, target_prefix);
                if let Some(other) = owner {
                    let mut msg = format!(
                        "cannot restore prefix `{target_prefix}`: it is now used by project `{other}`"
                    );
                    if let Some(hint) = source_rename_hint(reg, &other) {
                        msg.push_str(&format!(" — {hint}"));
                    }
                    return Err(msg);
                }
                unreadable = check_unreadable;
            }
            let report = app
                .undo_prefix_rename(
                    config_path.as_deref(),
                    || {
                        place
                            .read_config()
                            .map_err(|e| BackendError::Io(e.to_string()).into())
                    },
                    |body| {
                        place
                            .write_config(body)
                            .map_err(|e| BackendError::Io(e.to_string()).into())
                    },
                    crate::jiff_now_ms(),
                )
                .map_err(|e| e.to_string())?;
            let mut stderr = Vec::new();
            crate::collect_warnings(&app, &mut stderr);
            drop(app);
            drop(lock);
            crate::output::write_stderr_lines(&stderr);
            if let Some(target_prefix) = restored_prefix.as_deref() {
                prefix_check_notes(reg, &unreadable, None, target_prefix, &project.id);
            }
            let line = if report.rolled_back_interrupted {
                format!(
                    "rolled back interrupted prefix rename for `{}`: restored `{}` ({} task(s) restored)",
                    crate::terminal_safe(&project.id),
                    crate::terminal_safe(&report.to_prefix),
                    report.migrated
                )
            } else {
                format!(
                    "undid prefix rename for `{}`: {} -> {} ({} task(s) restored)",
                    crate::terminal_safe(&project.id),
                    crate::terminal_safe(&report.from_prefix),
                    crate::terminal_safe(&report.to_prefix),
                    report.migrated
                )
            };
            crate::output::write_stdout_line(&line)
                .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
        }
    }
}

fn prefix_owner(reg: &Registry, id: &str, prefix: &str) -> (Option<String>, Vec<String>) {
    let mut check = reg.find_prefix_owner(prefix, Some(id));
    if check.owner.is_none() {
        let adapters = crate::adapters();
        match cadet_sources::source_prefixes_with_adapters(reg, &adapters) {
            Ok(prefixes) => {
                check.unreadable.extend(prefixes.unchecked);
                check.owner = prefixes
                    .known
                    .iter()
                    .find_map(|(proj_id, used)| {
                        (proj_id != id && used.eq_ignore_ascii_case(prefix))
                            .then(|| proj_id.clone())
                    })
                    .or_else(|| {
                        prefixes.aliases.iter().find_map(|(proj_id, aliases)| {
                            (proj_id != id
                                && aliases.iter().any(|a| a.eq_ignore_ascii_case(prefix)))
                            .then(|| proj_id.clone())
                        })
                    });
            }
            Err(error) => {
                let message = error.to_string();
                if !check.unreadable.contains(&message) {
                    check.unreadable.push(message);
                }
            }
        }
    }
    (check.owner, check.unreadable)
}

fn check_prefix_unique(
    reg: &Registry,
    id: &str,
    prefix: &str,
    allow_prefix_hint: bool,
) -> Result<Vec<String>, String> {
    let trimmed = prefix.trim();
    let (owner, unreadable) = prefix_owner(reg, id, trimmed);
    if let Some(other) = owner {
        return Err(if allow_prefix_hint {
            format!(
                "prefix `{trimmed}` is already used by project `{other}` — pass --prefix to choose another"
            )
        } else {
            format!("prefix `{trimmed}` is already used by project `{other}`")
        });
    }
    Ok(unreadable)
}

fn source_rename_hint(reg: &Registry, owner: &str) -> Option<String> {
    reg.split_source_id(owner).map(|_| {
        format!("to give that project another prefix, run `cadet source rename {owner} --prefix <prefix>`")
    })
}

fn prefix_check_notes(
    reg: &Registry,
    unreadable: &[String],
    shared_owner: Option<&str>,
    prefix: &str,
    id: &str,
) {
    let mut notes = Vec::new();
    if let Some(other) = shared_owner {
        notes.push(format!(
            "prefix `{}` is already used by project `{other}` — use `--project {id}` for keys with this prefix",
            prefix.trim()
        ));
        notes.extend(source_rename_hint(reg, other));
    }
    if !unreadable.is_empty() {
        notes.push(format!(
            "could not check prefix of {} — run `cadet doctor` to inspect",
            unreadable.join(", ")
        ));
    }
    crate::print_notes(&notes);
}

// Taken once every prompt is answered, so a waiting person never holds the lock.
fn lock_registration(
    reg: &Registry,
    id: &str,
    seen: Option<&Project>,
) -> Result<std::fs::File, String> {
    let lock = crate::lock_project_id(reg, id).map_err(|e| e.to_string())?;
    reg.check_unmoved(id, seen).map_err(|e| e.to_string())?;
    Ok(lock)
}

fn put_project(reg: &mut Registry, mut project: Project) -> Result<(), String> {
    reg.check_new_id(&project.id)?;
    if project.dirs.is_empty()
        && let Some(registered) = reg.find(&project.id)
    {
        project.dirs = registered.dirs.clone();
    }
    if reg.default.is_none() {
        reg.default = Some(project.id.clone());
    }
    reg.upsert_project(project);
    Ok(())
}

/// Two new subcommands and a listing line, all reading the same `dirs`
/// field — `which` deliberately calls `dirmatch::resolve` rather than
/// re-deriving precedence, so what it reports is what actually happens.
fn dirs_cmd(reg: &mut Registry, id: &str, add: &[String], rm: &[String]) -> Result<(), String> {
    if reg.split_source_id(id).is_some() {
        return Err(format!(
            "a directory cannot select `{id}`, a project of a source — use --project, CADET_PROJECT or `cadet project use {id}`"
        ));
    }
    if add.is_empty() && rm.is_empty() {
        let project = reg.find(id).ok_or_else(|| unknown_project(reg, id))?;
        let mut out = String::new();
        if project.dirs.is_empty() {
            crate::output::push_line(&mut out, format_args!("(none)"));
        }
        for d in &project.dirs {
            crate::output::push_line(&mut out, format_args!("{}", d.display()));
        }
        return crate::output::write_stdout(&out)
            .map_err(|e| crate::output::stdout_write_error(e, None).to_string());
    }

    let n = reg.update(|reg| {
        let mut project = reg
            .find(id)
            .cloned()
            .ok_or_else(|| unknown_project(reg, id))?;
        for pattern in rm {
            let want = resolve_path(pattern)?;
            let before = project.dirs.len();
            project.dirs.retain(|d| d != &want);
            if project.dirs.len() == before {
                return Err(format!(
                    "`{}` is not a directory of `{id}` — run `cadet project dirs {id}` to see them",
                    want.display()
                ));
            }
        }
        for pattern in add {
            let want = resolve_path(pattern)?;
            if !project.dirs.contains(&want) {
                project.dirs.push(want);
            }
        }
        let n = project.dirs.len();
        reg.upsert_project(project);
        Ok(n)
    })?;
    crate::output::write_stdout_line(&format!(
        "`{id}` now has {n} director{}",
        if n == 1 { "y" } else { "ies" }
    ))
    .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
}

fn which(reg: &Registry) -> Result<(), String> {
    let cwd = std::env::current_dir().ok();
    // The same resolver the real commands use, so this cannot report one
    // thing while `cadet add` does another.
    let sel = crate::dirmatch::resolve(reg, None, cwd.as_deref())?;
    crate::output::write_stdout_line(&format!("{}  ({})", sel.project.id, sel.source.describe()))
        .map_err(|e| crate::output::stdout_write_error(e, None).to_string())
}

fn list(reg: &Registry) -> Result<(), String> {
    if reg.projects.is_empty() && reg.sources.is_empty() && reg.sources_error.is_none() {
        return crate::output::write_stdout_line("no projects — run `cadet project add <id>`")
            .map_err(|e| crate::output::stdout_write_error(e, None).to_string());
    }
    let mut out = String::new();
    for p in &reg.projects {
        push_project(&mut out, reg, p, &location(p));
        for d in &p.dirs {
            crate::output::push_line(&mut out, format_args!("{:<24}dir: {}", "", d.display()));
        }
    }
    crate::output::write_stdout(&out)
        .map_err(|e| crate::output::stdout_write_error(e, None).to_string())?;
    list_source_projects(reg)
}

fn location(p: &Project) -> String {
    match p.backend {
        BackendKind::Remote => {
            let url = p.url.as_deref().unwrap_or("");
            match &p.remote_project {
                Some(rp) if rp != &p.id => format!("{url} ({rp})"),
                _ => url.to_string(),
            }
        }
        BackendKind::Markdown | BackendKind::LocalDb => p
            .path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
    }
}

// The project of this id when it is registered at another place than `wanted`.
fn moved_from<'a>(
    registered: Option<&'a Project>,
    wanted: &Project,
    force: bool,
) -> Result<Option<&'a Project>, String> {
    let Some(old) = registered.filter(|old| !old.is_at(wanted)) else {
        return Ok(None);
    };
    if force {
        return Ok(Some(old));
    }
    Err(format!(
        "project `{}` is already registered at {} ({}) — pass --force to point it at {} instead, or choose another id",
        old.id,
        location(old),
        old.backend.as_str(),
        location(wanted),
    ))
}

fn left_behind(old: &Project) -> String {
    format!(
        " — it was at {} ({}), where nothing was changed",
        location(old),
        old.backend.as_str()
    )
}

fn push_project(out: &mut String, reg: &Registry, p: &Project, location: &str) {
    let marker = if reg.default.as_deref() == Some(p.id.as_str()) {
        "*"
    } else {
        " "
    };
    crate::output::push_line(
        out,
        format_args!("{marker} {:<12} {:<9} {location}", p.id, p.backend.as_str()),
    );
}

fn list_source_projects(reg: &Registry) -> Result<(), String> {
    if let Some(error) = &reg.sources_error {
        crate::output::write_stderr_line(&format!("⚠ {error}"));
    }
    let adapters = crate::adapters();
    let sources =
        cadet_sources::known_sources_with_adapters(reg, &adapters).map_err(|e| e.to_string())?;
    let mut out = String::new();
    for source in &sources {
        for known in &source.projects {
            let url = known.project.url.as_deref().unwrap_or_default();
            let details = reg
                .project_rename(&known.project.id)
                .map(crate::source::rename_details)
                .unwrap_or_default();
            let note = match known.access {
                cadet_sources::ProjectAccess::Listed => "",
                cadet_sources::ProjectAccess::Unlisted => "  (no longer listed)",
                cadet_sources::ProjectAccess::LostAccess => "  (access lost)",
                cadet_sources::ProjectAccess::Deleted => "  (deleted on source)",
            };
            let ro = if known.listed && known.capabilities.is_read_only() {
                "  [read-only]"
            } else {
                ""
            };
            push_project(
                &mut out,
                reg,
                &known.project,
                &format!("{url}{details}{note}{ro}"),
            );
        }
    }
    crate::output::write_stdout(&out)
        .map_err(|e| crate::output::stdout_write_error(e, None).to_string())?;
    for source in &sources {
        match (&source.config, source.synced_ms) {
            (Err(error), _) => {
                crate::output::write_stderr_line(&format!("⚠ {}", crate::terminal_safe(error)))
            }
            (Ok(_), Some(ms)) => {
                let partial = if source.completeness.is_partial() {
                    " (partial listing)"
                } else {
                    ""
                };
                crate::output::write_stdout_line(&format!(
                    "source `{}`: projects as of {}{partial}",
                    source.name,
                    crate::local_time(ms)
                ))
                .map_err(|e| crate::output::stdout_write_error(e, None).to_string())?;
            }
            (Ok(_), None) => crate::output::write_stdout_line(&format!(
                "source `{}`: has not listed its projects yet",
                source.name
            ))
            .map_err(|e| crate::output::stdout_write_error(e, None).to_string())?,
        }
    }
    if !sources.is_empty() {
        crate::output::write_stdout_line("`cadet source ls` asks again")
            .map_err(|e| crate::output::stdout_write_error(e, None).to_string())?;
    }
    Ok(())
}

/// Resolves each value in this order: the flag, then a prompt when
/// interactive, then a hard error naming the flag — the clig.dev rule that a
/// missing argument may prompt but must never *require* a prompt. `path` is
/// the one exception that isn't an error outside a TTY: with a project root
/// configured, `<root>/<id>/tasks` is exactly as good a default there as it
/// is inside a prompt, and treating the two modes differently would make
/// `project_root` mean two different things depending on `isatty(0)`.
fn add(reg: &mut Registry, new: NewProject) -> Result<(), String> {
    let NewProject {
        id,
        backend,
        path,
        url,
        remote_project,
        token,
        token_stdin,
        token_env,
        prefix,
        name,
        force,
        yes,
        dirs,
    } = new;
    if let Some((source_name, remote_id)) = reg.split_source_id(&id) {
        let local_requested = matches!(backend, Some(BackendArg::Markdown | BackendArg::LocalDb));
        if !local_requested {
            return add_on_source(
                reg,
                SourceProjectArgs {
                    source: source_name.to_string(),
                    remote_id: remote_id.to_string(),
                    path,
                    url,
                    remote_project,
                    token,
                    token_stdin,
                    token_env,
                    prefix,
                    name,
                    force,
                    yes,
                    dirs,
                    interactive: prompt::is_interactive(),
                },
            );
        }
    }
    reg.check_new_id(&id)?;
    // Stored absolute and tilde-expanded, exactly like `path` — one
    // expansion rule, applied once at write time rather than on every match.
    let resolved_dirs: Vec<std::path::PathBuf> = dirs
        .iter()
        .map(|d| resolve_path(d))
        .collect::<Result<_, _>>()?;
    let registered = reg.find(&id).cloned();
    let interactive = prompt::is_interactive() && !token_stdin;

    // Resolved before anything else that follows: it changes what the path
    // default means (a folder of notes vs. a single database file) and
    // where the generated config is written, so every later default has to
    // be computed after this, not before it.
    let default_backend = registered
        .as_ref()
        .map_or(BackendKind::Markdown, |p| p.backend);
    let backend: BackendKind = match backend {
        Some(b) => b.into(),
        None if interactive => {
            let got = prompt::ask("backend", Some(default_backend.as_str()))
                .map_err(|e| e.to_string())?;
            BackendKind::parse(&got).ok_or_else(|| {
                format!("unknown backend `{got}` — expected `markdown`, `local-db`, or `remote`")
            })?
        }
        None => default_backend,
    };

    if backend == BackendKind::Remote {
        return add_remote(
            reg,
            RemoteProjectArgs {
                id,
                path,
                url,
                remote_project,
                token,
                token_stdin,
                token_env,
                prefix,
                name,
                force,
                dirs: resolved_dirs,
                interactive,
            },
        );
    }

    for (flag, present) in [
        ("--url", url.is_some()),
        ("--remote-project", remote_project.is_some()),
        ("--token", token.is_some()),
        ("--token-stdin", token_stdin),
        ("--token-env", token_env.is_some()),
    ] {
        if present {
            return Err(format!("{flag} only applies to `--backend remote`"));
        }
    }

    let registered_path = registered
        .as_ref()
        .filter(|p| p.backend == backend)
        .and_then(|p| Some(p.path.as_ref()?.display().to_string()));
    let names_a_path = path.is_some();
    let default_path = registered_path.clone().or_else(|| match backend {
        BackendKind::Markdown => reg
            .project_root()
            .map(|r| r.join(&id).join("tasks").display().to_string()),
        // No project root involved: a local-db project's storage is a file
        // under the registry's own home, not under the (markdown-only)
        // notes root a user may have configured with `cadet project root`.
        BackendKind::LocalDb => Some(
            reg.root
                .join("projects")
                .join(format!("{id}.db"))
                .display()
                .to_string(),
        ),
        BackendKind::Remote => unreachable!("handled above"),
    });

    let path = match (path, interactive) {
        (Some(p), _) => p,
        (None, true) => {
            let got = prompt::ask("path", default_path.as_deref()).map_err(|e| e.to_string())?;
            if got.is_empty() {
                return Err("a path is required — pass --path".into());
            }
            got
        }
        (None, false) => default_path.ok_or_else(|| {
            "a path is required — pass --path, or set a root with `cadet project root <dir>`"
                .to_string()
        })?,
    };

    let stays = !names_a_path && registered_path.as_ref() == Some(&path);
    let root = match stays {
        true => PathBuf::from(&path),
        false => resolve_path(&path)?,
    };
    // `Project::place` is the single place that knows where a
    // project's config lives for each backend — shared with `load_config`
    // in `main.rs` so the two can't drift apart. `id` doesn't matter for
    // this lookup, only `path` and `backend` do, so it's fine to derive it
    // from a throwaway value ahead of the real `Project` built below.
    let project = Project {
        id: id.clone(),
        path: Some(root.clone()),
        place: None,
        backend,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: vec![],
    };
    let place = project
        .place()
        .ok_or_else(|| format!("{} does not name a file", root.display()))?;
    let Place {
        store,
        config: project_toml,
        ..
    } = &place;

    let moved = moved_from(registered.as_ref(), &project, force)?;

    // Read once: `project.toml` appearing or vanishing between here and the
    // adoption guard below would otherwise let a fresh root skip the gate.
    let read_existing = || match place.read_config() {
        Ok(src) => Ok(Some(src)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read {}: {e}", project_toml.display())),
    };
    let existing_src = read_existing()?;
    let is_readd = existing_src.is_some();
    // The folder may be on a drive that is not mounted: an empty one in its place would hide that.
    let missing = [(store, store.exists()), (project_toml, is_readd)]
        .into_iter()
        .find_map(|(path, is_there)| (!is_there).then_some(path));
    if let Some(missing) = missing.filter(|_| stays) {
        return Err(format!(
            "project `{id}` is registered at {} ({}), but {} is missing — bring it back, or pass --path to create it there or use another place",
            root.display(),
            backend.as_str(),
            missing.display()
        ));
    }
    if is_readd && !force {
        return Err(format!(
            "{} already exists — pass --force to use it",
            project_toml.display()
        ));
    }
    let (existing_doc, existing) = existing_src
        .as_deref()
        .map(|src| parse_project_toml(src, &project_toml.display().to_string()))
        .transpose()?
        .unzip();
    // `--path '~'` expands correctly and then roots a project at the user's
    // home directory, where every `.md` underneath becomes an adoption
    // candidate. `~` and `~/` are plausible things to type, so the
    // consequence gets a gate. A re-add skips the gate — a project's own
    // task files are exactly what would be counted — but no path adopts a
    // root on a walk that stopped early, so a folder that cannot be read
    // is refused rather than adopted on an undercount. `local-db` skips
    // this outright: `root` there is a single database file, not a folder
    // of notes.
    if backend == BackendKind::Markdown {
        if is_readd {
            let filter = existing
                .as_ref()
                .map(ProjectConfig::task_path_filter)
                .transpose()
                .map_err(|e| e.to_string())?
                .unwrap_or_default();
            ensure_scannable(store, &filter)?;
        } else {
            let found = count_markdown(store, Some(MANY_NOTES))?;
            if found > MANY_NOTES {
                let question = format!(
                    "{} already holds more than {MANY_NOTES} markdown files — every `.md` under a project root becomes a task. Use it anyway?",
                    root.display()
                );
                let approved = if yes {
                    true
                } else if interactive {
                    prompt::confirm(&question).map_err(|e| e.to_string())?
                } else {
                    false
                };
                if !approved {
                    return Err(format!(
                        "{} already holds more than {MANY_NOTES} markdown files — every `.md` under a project root becomes a task. Point --path at a subfolder, or pass --yes to use it anyway.",
                        root.display()
                    ));
                }
                ensure_scannable(store, &TaskPathFilter::default())?;
            }
            // At or under the limit the wire never tripped — see `markdown_files_under`.
        }
    }

    let default_prefix = existing
        .as_ref()
        .map(|c| c.prefix.clone())
        .unwrap_or_else(|| derive_prefix(&id));
    let default_name = existing
        .as_ref()
        .map(|c| c.name.clone())
        .unwrap_or_else(|| derive_name(&id));

    let prefix = match prefix {
        Some(p) => p,
        None if interactive => {
            prompt::ask("prefix", Some(&default_prefix)).map_err(|e| e.to_string())?
        }
        None => default_prefix,
    };

    let name = match name {
        Some(n) => n,
        None if interactive => {
            prompt::ask("name", Some(&default_name)).map_err(|e| e.to_string())?
        }
        None => default_name,
    };

    // A degenerate id (no ASCII alphanumerics, e.g. `日本` or `---`) derives
    // an empty prefix. Catching it here, by name, beats letting it fall
    // through to `ProjectConfig::parse`'s generic "project prefix must not
    // be empty" — that message doesn't say whose input caused it or how to
    // fix it.
    if prefix.trim().is_empty() {
        return Err(format!("id `{id}` yields no usable prefix — pass --prefix"));
    }

    let has_existing_config = existing.is_some();
    let prefix_changed = existing
        .as_ref()
        .is_some_and(|c| !c.prefix.eq_ignore_ascii_case(prefix.trim()));
    let refuse_collision = !has_existing_config || prefix_changed;
    let mut shared_owner = None;
    let mut unreadable_prefixes = Vec::new();
    if refuse_collision {
        check_prefix_unique(reg, &id, &prefix, !has_existing_config)?;
    }

    let lock = lock_registration(reg, &id, registered.as_ref())?;
    let still_there = || {
        let now = project.place().filter(|now| now.is_same(&place));
        now.ok_or_else(|| {
            format!(
                "{} was pointed elsewhere while this command was running — run it again",
                root.display()
            )
        })
    };
    still_there()?;
    if read_existing()? != existing_src {
        return Err(format!(
            "{} changed while this command was running — run it again",
            project_toml.display()
        ));
    }

    // Line endings and a byte order mark do not survive parsing, so the file itself never compares.
    let unchanged = existing_doc.as_ref().map(ToString::to_string);
    let body = render_project_toml(existing_doc, &id, &name, &prefix, reg.workflow.as_ref());
    ProjectConfig::parse(&body)
        .map_err(|e| format!("{} would not be valid: {e}", project_toml.display()))?;
    reg.update(|reg| {
        if refuse_collision {
            unreadable_prefixes = check_prefix_unique(reg, &id, &prefix, !has_existing_config)?;
        } else {
            (shared_owner, unreadable_prefixes) = prefix_owner(reg, &id, prefix.trim());
        }
        let made = match backend {
            BackendKind::Markdown => {
                std::fs::create_dir_all(store).map_err(|e| e.to_string())?;
                still_there()?
            }
            BackendKind::LocalDb => {
                for parent in [store, project_toml].into_iter().flat_map(|p| p.parent()) {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                // Opens (creating the file if absent) and runs its schema
                // migration now, so a bad `--path` is caught here rather than on
                // the first `cadet ls` against this project.
                let made = still_there()?;
                LocalDbBackend::initialize(&made).map_err(|e| e.to_string())?;
                made
            }
            BackendKind::Remote => unreachable!("handled above"),
        };
        if unchanged.as_ref() != Some(&body) {
            made.write_config(&body)
                .map_err(|e| not_written(project_toml, &e))?;
        }
        let was_remote = reg
            .find(&project.id)
            .is_some_and(|old| old.backend == BackendKind::Remote);
        if was_remote {
            cadet_sources::outbox::clear_explicit_project_active_target(&reg.root, &project.id)
                .map_err(|e| e.to_string())?;
            credentials::remove_project_token(&reg.root, &project.id)?;
        }
        put_project(
            reg,
            Project {
                dirs: resolved_dirs,
                ..project.clone()
            },
        )
    })?;
    drop(lock);
    prefix_check_notes(
        reg,
        &unreadable_prefixes,
        shared_owner.as_deref(),
        &prefix,
        &id,
    );
    let (action, at) = match (moved, &registered, is_readd) {
        (Some(_), _, _) => ("moved", "to"),
        (None, Some(_), _) => ("updated", "at"),
        (None, None, true) => ("registered", "at"),
        (None, None, false) => ("created", "at"),
    };
    let left = moved.map(left_behind).unwrap_or_default();
    crate::output::write_stdout_line(&format!(
        "{action} project `{id}` {at} {}{left}",
        root.display()
    ))
    .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
}

struct RemoteProjectArgs {
    id: String,
    path: Option<String>,
    url: Option<String>,
    remote_project: Option<String>,
    token: Option<String>,
    token_stdin: bool,
    token_env: Option<String>,
    prefix: Option<String>,
    name: Option<String>,
    force: bool,
    dirs: Vec<PathBuf>,
    interactive: bool,
}

fn add_remote(reg: &mut Registry, args: RemoteProjectArgs) -> Result<(), String> {
    let RemoteProjectArgs {
        id,
        path,
        url,
        remote_project,
        token,
        token_stdin,
        token_env,
        prefix,
        name,
        force,
        dirs,
        interactive,
    } = args;
    if path.is_some() {
        return Err(
            "--path does not apply to a remote project — use --url, or name a local --backend"
                .into(),
        );
    }
    let registered = reg.find(&id).cloned();
    let registered_url = registered.as_ref().and_then(|p| p.url.clone());
    let raw_url = match (url, interactive) {
        (Some(u), _) => u,
        (None, true) => {
            let got = prompt::ask("url", registered_url.as_deref()).map_err(|e| e.to_string())?;
            if got.is_empty() {
                return Err("a remote URL is required — pass --url".into());
            }
            got
        }
        (None, false) => registered_url.ok_or("a remote URL is required — pass --url")?,
    };
    let url = normalize_base_url(&raw_url)?;
    let is_here = |p: &&Project| p.url.as_ref().is_some_and(|at| is_same_address(at, &url));
    let at_same_url = registered.as_ref().filter(is_here);
    let url = at_same_url.and_then(|p| p.url.clone()).unwrap_or(url);
    let origin_changed = registered.is_some() && at_same_url.is_none();
    let remote_project = remote_project.or_else(|| at_same_url?.remote_project.clone());
    let given_env = token_env
        .map(|var| credentials::validate_token_env(&var))
        .transpose()?;
    let keeps_token_env = given_env.is_none() && token.is_none() && !token_stdin;
    let token_env = match &given_env {
        None if keeps_token_env => at_same_url.and_then(|p| p.token_env.clone()),
        given => given.clone(),
    };
    let mut project = Project {
        id: id.clone(),
        path: None,
        place: None,
        backend: BackendKind::Remote,
        url: Some(url.clone()),
        remote_project,
        token_env,
        source: None,
        dirs,
    };
    let remote_id = project.remote_id().to_string();
    validate_project_id(&remote_id)?;
    let moved = moved_from(registered.as_ref(), &project, force)?;

    let mut new_token = match token {
        Some(token) => Some(credentials::validate_token(&token)?),
        None if token_stdin => crate::source::read_token(true, &id)?,
        None => None,
    };
    let token = match (&new_token, &given_env, &project.token_env) {
        (Some(token), _, _) => Some(token.clone()),
        (None, Some(var), _) => Some(credentials::resolve_token_option(var)?),
        (None, None, Some(var)) => Some(credentials::resolve_token_env(var)?),
        (None, None, None) => None,
    };
    let token = match token {
        Some(token) => Token::given(&token)?,
        None => match credentials::resolve_token_to_register(&reg.root, &id, &url, !origin_changed)
        {
            Err(TokenError::Missing(_)) => {
                let asked = if interactive {
                    crate::source::read_token(false, &id)?
                } else {
                    None
                };
                let asked = asked.ok_or(
                    "a token is required — run this in a terminal, or pass --token-stdin or --token-env <VAR>",
                )?;
                Token::given(new_token.insert(asked))?
            }
            found => found?,
        },
    };
    crate::print_notes(token.warnings());
    crate::print_notes(&Vec::from_iter(credentials::insecure_url_warning(&url)));

    let remote =
        credentials::connect_project(reg, &project, &url, token).map_err(|e| e.to_string())?;
    let existed = remote.project_exists();
    crate::print_remote_warnings(&remote);
    let existed = existed.map_err(|e| match e {
        BackendError::TokenRejected if new_token.is_none() => {
            format!("{e}, or give another one with --token-stdin")
        }
        e => e.to_string(),
    })?;
    let mut remote_prefix_check: Option<String> = None;
    let precheck_unreadable;
    let mut attached_shared_owner = None;
    let mut attached_prefix = String::new();
    let attached_config_toml: String;
    if existed {
        if (prefix.is_some() || name.is_some()) && !force {
            return Err(format!(
                "remote project `{remote_id}` already exists — pass --force to change its name or prefix, or omit --prefix/--name to attach"
            ));
        }
        let (existing_toml, version) = remote.load_project_toml().map_err(|e| e.to_string())?;
        let display = project.config_display();
        let (doc, existing) = parse_project_toml(&existing_toml, &display)?;
        if force {
            let (resolved_name, resolved_prefix) =
                resolve_remote_metadata(&remote_id, Some(&existing), name, prefix, interactive)?;
            let trimmed_prefix = resolved_prefix.trim();
            if !trimmed_prefix.eq_ignore_ascii_case(&existing.prefix) {
                precheck_unreadable = reg.with_current(|current| {
                    check_prefix_unique(current, &id, trimmed_prefix, false)
                })?;
                remote_prefix_check = Some(trimmed_prefix.to_string());
            } else {
                (attached_shared_owner, precheck_unreadable) =
                    reg.with_current(|current| Ok(prefix_owner(current, &id, &existing.prefix)))?;
                attached_prefix = existing.prefix.clone();
            }
            if (resolved_name.as_str(), trimmed_prefix)
                != (existing.name.as_str(), existing.prefix.as_str())
            {
                let body = render_project_toml(
                    Some(doc),
                    &remote_id,
                    &resolved_name,
                    trimmed_prefix,
                    None,
                );
                ProjectConfig::parse(&body)
                    .map_err(|e| format!("{display} would not be valid: {e}"))?;
                remote
                    .save_project_toml(&body, Some(version))
                    .map_err(|e| e.to_string())?;
                attached_config_toml = body;
            } else {
                attached_config_toml = existing_toml;
            }
        } else {
            (attached_shared_owner, precheck_unreadable) =
                reg.with_current(|current| Ok(prefix_owner(current, &id, &existing.prefix)))?;
            attached_prefix = existing.prefix.clone();
            attached_config_toml = existing_toml;
        }
    } else {
        let (resolved_name, resolved_prefix) =
            resolve_remote_metadata(&remote_id, None, name, prefix, interactive)?;
        let trimmed_prefix = resolved_prefix.trim();
        precheck_unreadable =
            reg.with_current(|current| check_prefix_unique(current, &id, trimmed_prefix, true))?;
        remote_prefix_check = Some(trimmed_prefix.to_string());
        let body = render_project_toml(
            None,
            &remote_id,
            &resolved_name,
            trimmed_prefix,
            reg.workflow.as_ref(),
        );
        ProjectConfig::parse(&body)
            .map_err(|e| format!("generated project config would not parse: {e}"))?;
        let created = remote
            .create_project_with_force(&body, force)
            .map_err(|e| e.to_string())?;
        if let Some(reason) = created.not_shared_reason {
            crate::print_note(&format!(
                "project `{remote_id}` exists on the server, but no client sees it yet because it is hidden by {} — update that setting on the server; a client cannot change the server's filter",
                crate::terminal_safe(&reason)
            ));
            return crate::output::write_stdout_line(&format!(
                "created remote project `{remote_id}` at {url} (not shared by the server)"
            ))
            .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string());
        }
        attached_config_toml = created.config_toml;
    }

    let lock = lock_registration(reg, &id, registered.as_ref())?;
    let mut remote_notes = Vec::new();
    let mut reg_unreadable = Vec::new();
    reg.update(|reg| {
        if let Some(ref checked_prefix) = remote_prefix_check {
            let (owner, unreadable) = prefix_owner(reg, &id, checked_prefix);
            if let Some(other) = owner {
                remote_notes.push(format!(
                    "prefix `{checked_prefix}` was taken by `{other}` while saving to the remote server — use `--project {id}` for keys with this prefix"
                ));
                remote_notes.extend(source_rename_hint(reg, &other));
            }
            reg_unreadable = unreadable;
        }
        if keeps_token_env && !origin_changed {
            project.token_env = reg.find(&id).and_then(|p| p.token_env.clone());
        }
        put_project(reg, project)?;
        if moved.is_some() && reg.index_path().exists() {
            let index = SqliteIndex::open(&reg.index_path()).map_err(|e| e.to_string())?;
            index.purge_project(&id).map_err(|e| e.to_string())?;
        }
        let index = SqliteIndex::open(&reg.index_path()).map_err(|e| e.to_string())?;
        index
            .cache_project_config(&id, &attached_config_toml)
            .map_err(|e| e.to_string())?;
        cadet_sources::outbox::clear_explicit_project_active_target(&reg.root, &id)
            .map_err(|e| e.to_string())?;
        match (&new_token, &given_env) {
            (Some(token), _) => credentials::save_project_token(&reg.root, &id, &url, token),
            (None, Some(_)) => credentials::remove_project_token(&reg.root, &id),
            (None, None) => {
                credentials::drop_unusable_project_token(&reg.root, &id, &url, !origin_changed)
            }
        }
    })?;
    drop(lock);
    let unreadable = if remote_prefix_check.is_some() {
        reg_unreadable
    } else {
        precheck_unreadable
    };
    prefix_check_notes(
        reg,
        &unreadable,
        attached_shared_owner.as_deref(),
        &attached_prefix,
        &id,
    );
    crate::print_notes(&remote_notes);
    let action = if existed { "attached" } else { "created" };
    let left = moved.map(left_behind).unwrap_or_default();
    let line = if remote_id != id {
        format!("{action} remote project `{id}` ({remote_id}) at {url}{left}")
    } else {
        format!("{action} remote project `{id}` at {url}{left}")
    };
    crate::output::write_stdout_line(&line)
        .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())
}

struct SourceProjectArgs {
    source: String,
    remote_id: String,
    path: Option<String>,
    url: Option<String>,
    remote_project: Option<String>,
    token: Option<String>,
    token_stdin: bool,
    token_env: Option<String>,
    prefix: Option<String>,
    name: Option<String>,
    force: bool,
    yes: bool,
    dirs: Vec<String>,
    interactive: bool,
}

enum AddToFilterOutcome {
    Added,
    AlreadyIncluded,
    NowExcluded(String),
}

fn add_to_filter_command(source_name: &str, config: &SourceConfig, project_id: &str) -> String {
    let mut parts = vec![
        "cadet".to_string(),
        "source".to_string(),
        "add".to_string(),
        shell_arg(source_name),
    ];
    if config.kind != CADET_SOURCE {
        parts.push("--type".to_string());
        parts.push(shell_arg(&config.kind));
    }
    parts.push("--url".to_string());
    parts.push(shell_arg(config.endpoint()));
    if let Some(account) = &config.account {
        parts.push("--account".to_string());
        parts.push(shell_arg(account));
    }
    if let Some(projects) = &config.projects {
        for pattern in projects {
            parts.push("--only".to_string());
            parts.push(shell_arg(pattern));
        }
    }
    if !config
        .projects
        .as_ref()
        .is_some_and(|list| list.iter().any(|p| p == project_id))
    {
        parts.push("--only".to_string());
        parts.push(shell_arg(project_id));
    }
    for pattern in &config.exclude {
        parts.push("--exclude".to_string());
        parts.push(shell_arg(pattern));
    }
    if let Some(var) = &config.token_env {
        parts.push("--token-env".to_string());
        parts.push(shell_arg(var));
    }
    parts.push("--force".to_string());
    parts.join(" ")
}

fn cache_source_project(reg: &Registry, source_name: &str, full_id: &str, config_toml: &str) {
    let adapters = crate::adapters();
    if let Err(err) = cadet_sources::refresh_source_with_adapters(
        reg,
        source_name,
        crate::jiff_now_ms(),
        &adapters,
        &crate::print_note,
    ) {
        crate::print_note(&format!(
            "project `{full_id}` was created, but refreshing source `{source_name}` failed: {err}"
        ));
    }
    match SqliteIndex::open(&reg.index_path()) {
        Ok(index) => {
            if let Err(err) = index.cache_project_config(full_id, config_toml) {
                crate::print_note(&format!(
                    "project `{full_id}` was created, but caching its config failed: {err}"
                ));
            }
        }
        Err(err) => crate::print_note(&format!(
            "project `{full_id}` was created, but opening the local index failed: {err}"
        )),
    }
    match cadet_sources::prefix_warnings_with_adapters(reg, &adapters) {
        Ok(warnings) => crate::print_notes(&warnings),
        Err(err) => crate::print_note(&format!("could not check prefixes: {err}")),
    }
}

fn add_on_source(reg: &mut Registry, args: SourceProjectArgs) -> Result<(), String> {
    let SourceProjectArgs {
        source,
        remote_id,
        path,
        url,
        remote_project,
        token,
        token_stdin,
        token_env,
        prefix,
        name,
        force,
        yes,
        dirs,
        interactive,
    } = args;

    for (flag, present) in [
        ("--path", path.is_some()),
        ("--url", url.is_some()),
        ("--remote-project", remote_project.is_some()),
        ("--token", token.is_some()),
        ("--token-stdin", token_stdin),
        ("--token-env", token_env.is_some()),
        ("--yes", yes),
        ("--dir", !dirs.is_empty()),
    ] {
        if present {
            return Err(format!(
                "{flag} does not apply when creating a project on source `{source}`"
            ));
        }
    }

    let source_config = reg.source(&source)?.clone();
    let adapters = crate::adapters();
    let adapter = adapters
        .resolve_configured(&source, &source_config)
        .map_err(|e| e.to_string())?;
    if !adapter
        .descriptor()
        .capabilities
        .supports(Capability::Create)
    {
        return Err(format!(
            "source `{source}` does not support creating projects"
        ));
    }
    validate_new_project_id(&remote_id)?;
    let filter = source_config.filter()?;
    let client_decision = filter.decision(&remote_id);
    let matched_projects = filter
        .projects
        .as_ref()
        .is_none_or(|list| list.iter().any(|p| p.matches(&remote_id)));

    if !force {
        match &client_decision {
            FilterDecision::Included => {}
            FilterDecision::Excluded { pattern } => {
                return Err(format!(
                    "project `{remote_id}` is hidden by this client's `exclude` filter (`{pattern}`) for source `{source}` in config.toml — pass --force to create it anyway"
                ));
            }
            FilterDecision::NotIncluded => {
                return Err(format!(
                    "project `{remote_id}` does not match this client's `projects` filter for source `{source}` in config.toml — pass --force to create it anyway"
                ));
            }
        }
    }

    let (resolved_name, resolved_prefix) =
        resolve_remote_metadata(&remote_id, None, name, prefix, interactive)?;
    let trimmed_prefix = resolved_prefix.trim();
    let body = render_project_toml(
        None,
        &remote_id,
        &resolved_name,
        trimmed_prefix,
        reg.workflow.as_ref(),
    );
    ProjectConfig::parse(&body)
        .map_err(|e| format!("generated project config would not parse: {e}"))?;

    let created = cadet_sources::create_source_project_with_adapters(
        reg,
        &source,
        &remote_id,
        &body,
        force,
        &adapters,
        &crate::print_note,
    )
    .map_err(|e| e.to_string())?;

    let full_id = format!("{source}/{remote_id}");
    let server_shared = created.not_shared_reason.is_none();

    if server_shared && client_decision == FilterDecision::Included {
        cache_source_project(reg, &source, &full_id, &created.config_toml);
        return crate::output::write_stdout_line(&format!(
            "created project `{full_id}` on source `{source}` at {}",
            source_config.endpoint()
        ))
        .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string());
    }

    crate::output::write_stdout_line(&format!(
        "created project `{remote_id}` on source `{source}` at {}",
        source_config.endpoint()
    ))
    .map_err(|e| crate::output::stdout_write_error(e, crate::output::SAVED).to_string())?;

    if let Some(reason) = &created.not_shared_reason {
        crate::print_note(&format!(
            "project `{remote_id}` exists on the server, but no client sees it yet because it is hidden by {} — update that setting on the server; a client cannot change the server's filter",
            crate::terminal_safe(reason)
        ));
    }

    match client_decision {
        FilterDecision::Included => {}
        FilterDecision::Excluded { pattern } => {
            let note = if matched_projects {
                format!(
                    "project `{remote_id}` is hidden on this client by `exclude` (`{pattern}`) in [sources.{source}] in config.toml — adding it to `projects` would not show it; update `exclude` in config.toml to see it"
                )
            } else {
                format!(
                    "project `{remote_id}` is hidden on this client by `exclude` (`{pattern}`) and does not match `projects` in [sources.{source}] in config.toml — adding it to `projects` alone would not show it; update both in config.toml to see it"
                )
            };
            crate::print_note(&note);
        }
        FilterDecision::NotIncluded => {
            let cmd = add_to_filter_command(&source, &source_config, &remote_id);
            if interactive {
                let question = format!(
                    "project `{remote_id}` does not match source `{source}`'s `projects` filter in config.toml. Add `{remote_id}` to it?"
                );
                let accepted = match prompt::confirm(&question) {
                    Ok(answer) => answer,
                    Err(err) => {
                        crate::print_note(&format!(
                            "could not read prompt answer ({err}); left source `{source}`'s filter unchanged — to show `{full_id}`, run: {cmd}"
                        ));
                        return Ok(());
                    }
                };
                if accepted {
                    let mut noop: Option<AddToFilterOutcome> = None;
                    let outcome = match reg.update(|current| {
                        let mut cfg = current.source(&source)?.clone();
                        let current_filter = cfg.filter()?;
                        match current_filter.decision(&remote_id) {
                            FilterDecision::Included => {
                                noop = Some(AddToFilterOutcome::AlreadyIncluded);
                                Err(String::new())
                            }
                            FilterDecision::Excluded { pattern } => {
                                noop = Some(AddToFilterOutcome::NowExcluded(pattern.to_string()));
                                Err(String::new())
                            }
                            FilterDecision::NotIncluded => {
                                if let Some(list) = &mut cfg.projects
                                    && !list.iter().any(|p| p == &remote_id)
                                {
                                    list.push(remote_id.clone());
                                }
                                current.put_source(&source, &cfg, true)?;
                                Ok(AddToFilterOutcome::Added)
                            }
                        }
                    }) {
                        Ok(outcome) => Ok(outcome),
                        Err(err) => match noop {
                            Some(outcome) => Ok(outcome),
                            None => Err(err),
                        },
                    };
                    match outcome {
                        Ok(AddToFilterOutcome::Added | AddToFilterOutcome::AlreadyIncluded) => {
                            if server_shared {
                                cache_source_project(reg, &source, &full_id, &created.config_toml);
                                crate::output::write_stdout_line(&format!(
                                    "added `{remote_id}` to source `{source}`'s filter — use it as `{full_id}`"
                                ))
                                .map_err(|e| {
                                    crate::output::stdout_write_error(e, crate::output::SAVED)
                                        .to_string()
                                })?;
                            } else {
                                crate::output::write_stdout_line(&format!(
                                    "added `{remote_id}` to source `{source}`'s filter — it will appear as `{full_id}` once the server shares it"
                                ))
                                .map_err(|e| {
                                    crate::output::stdout_write_error(e, crate::output::SAVED)
                                        .to_string()
                                })?;
                            }
                        }
                        Ok(AddToFilterOutcome::NowExcluded(pattern)) => {
                            crate::print_note(&format!(
                                "source `{source}` now hides `{remote_id}` via `exclude` (`{pattern}`) in config.toml — left config.toml unchanged"
                            ));
                        }
                        Err(err) => {
                            crate::print_note(&format!(
                                "could not update source `{source}` in config.toml: {err} — to show `{full_id}`, run: {cmd}"
                            ));
                        }
                    }
                } else {
                    crate::print_note(&format!(
                        "left source `{source}`'s filter unchanged — to show `{full_id}` later, run: {cmd}"
                    ));
                }
            } else {
                crate::print_note(&format!(
                    "project `{remote_id}` does not match source `{source}`'s `projects` filter in config.toml — to show it on this client, run: {cmd}"
                ));
            }
        }
    }
    Ok(())
}

fn resolve_remote_metadata(
    remote_id: &str,
    existing: Option<&ProjectConfig>,
    name: Option<String>,
    prefix: Option<String>,
    interactive: bool,
) -> Result<(String, String), String> {
    let default_prefix = existing
        .map(|c| c.prefix.clone())
        .unwrap_or_else(|| derive_prefix(remote_id));
    let default_name = existing
        .map(|c| c.name.clone())
        .unwrap_or_else(|| derive_name(remote_id));
    let prefix = match prefix {
        Some(p) => p,
        None if interactive => {
            prompt::ask("prefix", Some(&default_prefix)).map_err(|e| e.to_string())?
        }
        None => default_prefix,
    };
    let name = match name {
        Some(n) => n,
        None if interactive => {
            prompt::ask("name", Some(&default_name)).map_err(|e| e.to_string())?
        }
        None => default_name,
    };
    if prefix.trim().is_empty() {
        return Err(format!(
            "id `{remote_id}` yields no usable prefix — pass --prefix"
        ));
    }
    Ok((name, prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use cadet_backend_markdown::MarkdownBackend;

    #[cfg(unix)]
    struct LockedDir {
        root: std::path::PathBuf,
        locked: std::path::PathBuf,
        _tmp: Option<tempfile::TempDir>,
    }

    #[cfg(unix)]
    impl LockedDir {
        fn new() -> Option<Self> {
            let tmp = tempfile::tempdir().unwrap();
            let mut locked = Self::inside(tmp.path())?;
            locked._tmp = Some(tmp);
            Some(locked)
        }

        fn inside(root: &std::path::Path) -> Option<Self> {
            use std::os::unix::fs::PermissionsExt;

            let locked = root.join("sub");
            std::fs::create_dir_all(&locked).unwrap();
            std::fs::write(locked.join("hidden.md"), "x").unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::read_dir(&locked).is_ok() {
                let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
                crate::output::write_stderr_line(
                    "skipped: this user reads a 0o000 directory, so the unreadable-directory guard was never exercised",
                );
                return None;
            }
            Some(Self {
                root: root.to_path_buf(),
                locked,
                _tmp: None,
            })
        }

        fn root(&self) -> &std::path::Path {
            &self.root
        }

        fn locked(&self) -> &std::path::Path {
            &self.locked
        }
    }

    #[cfg(unix)]
    impl Drop for LockedDir {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;

            let _ = std::fs::set_permissions(&self.locked, std::fs::Permissions::from_mode(0o755));
        }
    }

    #[test]
    fn derive_prefix_uppercases_and_truncates_to_four() {
        assert_eq!(derive_prefix("juggler"), "JUGG");
    }

    #[test]
    fn derive_prefix_drops_non_alphanumerics() {
        assert_eq!(derive_prefix("my-app"), "MYAP");
    }

    #[test]
    fn derive_prefix_of_a_degenerate_id_is_empty() {
        assert_eq!(derive_prefix("---"), "");
        assert_eq!(derive_prefix("日本"), "");
    }

    #[test]
    fn derive_name_capitalizes_the_first_character() {
        assert_eq!(derive_name("juggler"), "Juggler");
    }

    #[test]
    fn derive_name_of_an_empty_id_is_empty() {
        assert_eq!(derive_name(""), "");
    }

    #[test]
    fn expand_tilde_expands_a_leading_tilde_slash() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(expand_tilde("~/x").unwrap(), PathBuf::from(home).join("x"));
    }

    #[test]
    fn expand_tilde_expands_a_bare_tilde() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(expand_tilde("~").unwrap(), PathBuf::from(home));
    }

    #[test]
    fn expand_tilde_rejects_another_users_home() {
        assert!(expand_tilde("~other/x").is_err());
        assert!(expand_tilde("~other").is_err());
    }

    #[test]
    fn expand_tilde_leaves_an_ordinary_path_alone() {
        assert_eq!(expand_tilde("/tmp/x").unwrap(), PathBuf::from("/tmp/x"));
    }

    #[test]
    fn expand_tilde_leaves_a_relative_path_alone() {
        assert_eq!(
            expand_tilde("relative/x").unwrap(),
            PathBuf::from("relative/x")
        );
    }

    const CUSTOMISED: &str = r#"# hand-written
[project]
id = "old"
name = "Old"
prefix = "OLD"

[tasks]
match = "frontmatter"
exclude = ["archive/**"]

[workflow]
states = ["todo", "review", "done"]
initial = "todo"
terminal = ["done"]

[[fields]]
name = "estimate"
type = "int"
"#;

    #[test]
    fn render_rewrites_only_id_name_and_prefix() {
        let got = render_project_toml(CUSTOMISED.parse().ok(), "new", "New", "NEW", None);
        assert!(got.contains(r#"id = "new""#), "{got}");
        assert!(got.contains(r#"name = "New""#), "{got}");
        assert!(got.contains(r#"prefix = "NEW""#), "{got}");
        assert!(got.contains("estimate"), "{got}");
        assert!(got.contains("review"), "{got}");
        assert!(got.contains("archive/**"), "{got}");
        assert!(got.contains("# hand-written"), "{got}");
    }

    #[test]
    fn render_without_an_existing_config_uses_the_template() {
        let got = render_project_toml(None, "fresh", "Fresh", "FR", None);
        let cfg = ProjectConfig::parse(&got).unwrap();
        assert_eq!(cfg.id, "fresh");
        assert_eq!(cfg.prefix, "FR");
        assert!(cfg.fields.is_empty());
        assert!(
            !got.contains("{id}"),
            "placeholders must be replaced: {got}"
        );
    }

    #[test]
    fn render_keeps_comments_and_an_inline_project_table() {
        let render = |src: &str| {
            let doc = Some(src.parse().unwrap());
            render_project_toml(doc, "p", "P", "NEW", None)
        };
        assert_eq!(
            render("[project]\nid = 'p' # mine\n# short\nprefix = \"OLD\"  # two\nname = \"P\"\n"),
            "[project]\nid = 'p' # mine\n# short\nprefix = \"NEW\"  # two\nname = \"P\"\n"
        );
        assert_eq!(
            render("project = { id = \"p\", name = \"P\", prefix = \"OLD\", owner = \"me\" }\n"),
            "project = { id = \"p\", name = \"P\", prefix = \"NEW\", owner = \"me\" }\n"
        );
    }

    #[test]
    fn a_config_that_is_not_valid_is_refused_with_its_place_and_reason() {
        let valid = render_project_toml(None, "p", "P", "PP", None);
        for (broken, reason) in [
            (valid.replace("id = \"p\"", "id = \"p"), "line 2"),
            (valid.replace("[project]", "[projects]"), "[project]"),
            (valid.replace("prefix =", "prefx ="), "prefix"),
            (
                format!("{valid}\n[[fields]]\nname = \"size\"\ntype = \"huge\"\n"),
                "size",
            ),
        ] {
            let err = parse_project_toml(&broken, "/p/project.toml").unwrap_err();
            assert!(err.contains("/p/project.toml is not a valid"), "{err}");
            assert!(err.contains(reason), "{err}");
        }
    }

    #[test]
    fn count_markdown_stops_once_the_limit_is_exceeded() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..10 {
            std::fs::write(dir.path().join(format!("n{i}.md")), "x").unwrap();
        }
        assert_eq!(count_markdown(dir.path(), Some(3)).unwrap(), 4);
        assert_eq!(count_markdown(dir.path(), Some(100)).unwrap(), 10);
    }

    #[test]
    fn count_markdown_recurses_but_skips_dot_entries_and_other_extensions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::create_dir_all(dir.path().join(".hidden")).unwrap();
        std::fs::write(dir.path().join("a.md"), "x").unwrap();
        std::fs::write(dir.path().join("sub/b.md"), "x").unwrap();
        std::fs::write(dir.path().join("sub/c.txt"), "x").unwrap();
        std::fs::write(dir.path().join(".hidden/d.md"), "x").unwrap();
        std::fs::write(dir.path().join(".e.md"), "x").unwrap();
        assert_eq!(count_markdown(dir.path(), Some(100)).unwrap(), 2);
    }

    #[test]
    fn count_markdown_of_a_missing_folder_is_zero() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            count_markdown(&dir.path().join("nope"), Some(100)).unwrap(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn count_markdown_and_markdown_files_agree_on_unreadable_directories() {
        let Some(locked) = LockedDir::new() else {
            return;
        };
        let want = locked.locked().display().to_string();

        let count_err = count_markdown(locked.root(), Some(100)).unwrap_err();
        let backend_err = MarkdownBackend::new(locked.root().to_path_buf())
            .markdown_files()
            .unwrap_err()
            .to_string();

        assert!(
            count_err.contains(&want),
            "count_markdown said: {count_err}"
        );
        assert!(
            backend_err.contains(&want),
            "markdown_files said: {backend_err}"
        );
    }

    #[test]
    fn the_template_is_valid_toml() {
        assert!(TEMPLATE.parse::<toml_edit::DocumentMut>().is_ok());
    }

    #[test]
    fn resolve_path_makes_a_relative_path_absolute() {
        let got = resolve_path("relative/x").unwrap();
        assert!(got.is_absolute(), "{got:?}");
    }

    #[test]
    fn resolve_path_leaves_an_absolute_path_absolute() {
        let got = resolve_path("/tmp/x").unwrap();
        assert_eq!(got, PathBuf::from("/tmp/x"));
    }
}
