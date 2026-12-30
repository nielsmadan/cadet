use crate::Source;
use crate::sources::parse_sources;
use cadet_backend_local_db::{Place, replace_file};
use std::fs::TryLockError;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The project id the environment selects, if any. A blank value counts as
/// unset: `CADET_PROJECT=` left in a shell profile means "no override", not
/// "select the project with the empty name".
pub fn env_project() -> Option<String> {
    std::env::var("CADET_PROJECT")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Writes `dirs` into a project table, or removes the key when there are none.
/// Shared by `save`'s two branches — the existing-table and new-table paths —
/// because writing this twice is how a `dirs = []` gets left behind in one of
/// them and not the other.
fn write_dirs(tbl: &mut toml_edit::Table, dirs: &[PathBuf]) {
    if dirs.is_empty() {
        tbl.remove("dirs");
        return;
    }
    let mut arr = toml_edit::Array::new();
    for d in dirs {
        arr.push(d.to_string_lossy().as_ref());
    }
    tbl["dirs"] = toml_edit::value(arr);
}

/// A directory named by an environment variable. A blank or whitespace-only
/// value counts as unset — `CADET_HOME=` left in a shell profile means "no
/// override", not "put the registry in the current working directory". Same
/// rule `env_project` applies, for the same reason.
fn env_dir(key: &str) -> Option<PathBuf> {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
}

/// Split out from `home` so it is testable without mutating process
/// environment, which is `unsafe` in edition 2024 and racy under a parallel
/// test runner.
fn resolve_home(
    cadet_home: Option<PathBuf>,
    xdg_config: Option<PathBuf>,
    home: Option<PathBuf>,
) -> PathBuf {
    if let Some(h) = cadet_home {
        return h;
    }
    if let Some(x) = xdg_config {
        return x.join("cadet");
    }
    home.map(|h| h.join(".config").join("cadet"))
        .unwrap_or_else(|| PathBuf::from(".cadet"))
}

/// The one piece of local state that is NOT disposable: it is how a fresh
/// install finds your data (spec §3).
#[derive(Debug, Clone)]
pub struct Registry {
    pub root: PathBuf,
    pub projects: Vec<Project>,
    pub sources: Vec<Source>,
    pub sources_error: Option<String>,
    pub default: Option<String>,
    pub project_root: Option<PathBuf>,
    /// The workflow new projects are created with. `None` — the state of
    /// every registry written before this key existed — means the built-in
    /// template, so an untouched registry behaves exactly as it did.
    pub workflow: Option<cadet_core::Workflow>,
    /// Defaults for new tasks in every project. A project's own `[defaults]`
    /// wins over this — unlike `[workflow]`, which is copied once at project
    /// creation, because at creation time there is no project config to
    /// consult and at task creation time there is.
    pub defaults: cadet_core::Defaults,
    // The document `load_from` parsed, kept around so `save` can mutate it
    // in place instead of building a fresh one from scratch — that's what
    // lets unknown top-level keys, and unknown keys inside a `[projects.x]`
    // table, survive a load/save round trip instead of being silently
    // dropped. `None` when there was nothing to load (fresh registry).
    pub(crate) doc: Option<toml_edit::DocumentMut>,
}

pub fn validate_token_env(raw: &str) -> Result<String, String> {
    if raw.is_empty()
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '=')
    {
        return Err(
            "invalid name of a token environment variable — give the name of a variable, not the token"
                .into(),
        );
    }
    Ok(raw.to_string())
}

fn write_project_entry(tbl: &mut toml_edit::Table, p: &Project) {
    tbl["backend"] = toml_edit::value(p.backend.as_str());
    match p.backend {
        BackendKind::Remote => {
            tbl.remove("path");
            if let Some(url) = &p.url {
                tbl["url"] = toml_edit::value(url.as_str());
            } else {
                tbl.remove("url");
            }
            match &p.remote_project {
                Some(rp) => tbl["remote_project"] = toml_edit::value(rp.as_str()),
                None => {
                    tbl.remove("remote_project");
                }
            }
            match &p.token_env {
                Some(te) => tbl["token_env"] = toml_edit::value(te.as_str()),
                None => {
                    tbl.remove("token_env");
                }
            }
        }
        BackendKind::Markdown | BackendKind::LocalDb => {
            if let Some(path) = &p.path {
                tbl["path"] = toml_edit::value(path.to_string_lossy().as_ref());
            }
            tbl.remove("url");
            tbl.remove("remote_project");
            tbl.remove("token_env");
        }
    }
    write_dirs(tbl, &p.dirs);
}

/// Which backend a project's data lives in. Absent in the file means
/// `Markdown` — the only backend that existed before this field did, so a
/// registry with no `backend` key must keep working untouched. An
/// unrecognised value is a loud error rather than a silent default: pointing
/// a local-db project at a directory that does not exist reports a
/// confusing I/O error instead of the real problem (spec §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendKind {
    #[default]
    Markdown,
    LocalDb,
    Remote,
}

impl BackendKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            BackendKind::Markdown => "markdown",
            BackendKind::LocalDb => "local-db",
            BackendKind::Remote => "remote",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "markdown" => Some(BackendKind::Markdown),
            "local-db" => Some(BackendKind::LocalDb),
            "remote" => Some(BackendKind::Remote),
            _ => None,
        }
    }
}

fn place_of(backend: BackendKind, path: &Path) -> Option<Place> {
    match backend {
        BackendKind::Markdown => {
            let store = resolved(path);
            let config = store.join("project.toml");
            Some(Place::new(store, config))
        }
        // The config sits next to the configured name, not next to the file it may link to.
        BackendKind::LocalDb => {
            let path = std::path::absolute(path).ok()?;
            let folder = resolved(path.parent()?);
            Some(Place::select(&folder, path.file_name()?, resolved))
        }
        BackendKind::Remote => None,
    }
}

#[derive(Debug, Clone)]
pub struct Project {
    pub id: String,
    pub path: Option<PathBuf>,
    // Where `path` led when the registry was read. One command uses this place throughout, even
    // if a link in `path` moves meanwhile.
    pub place: Option<Place>,
    pub backend: BackendKind,
    pub url: Option<String>,
    pub remote_project: Option<String>,
    pub token_env: Option<String>,
    pub source: Option<String>,
    /// Directories whose contents belong to this project, as glob patterns.
    /// A command run from a matching directory selects this project without
    /// `--project`. Empty for every project that has never configured one,
    /// which is what keeps an existing registry behaving exactly as before.
    pub dirs: Vec<PathBuf>,
}

// A link pointed at another store is another place, though the configured path stays the same.
fn resolved(path: &Path) -> PathBuf {
    // As many links in a row as Linux follows.
    resolve(path, 40).unwrap_or_else(|| path.to_path_buf())
}

// Unlike `canonicalize`, also names the place of a store that does not exist yet.
fn resolve(path: &Path, links: u8) -> Option<PathBuf> {
    if let Ok(found) = path.canonicalize() {
        return Some(found);
    }
    let folder = match path.parent()? {
        here if here.as_os_str().is_empty() => Path::new("."),
        folder => folder,
    };
    match path.read_link() {
        Ok(target) => resolve(&folder.join(target), links.checked_sub(1)?),
        Err(_) => Some(resolve(folder, links)?.join(path.file_name()?)),
    }
}

impl Project {
    /// Where this project's hand-editable config lives: inside the folder
    /// for `markdown` (`path` names the folder), in the sibling `.toml` next
    /// to the storage file for `local-db` (`path` names the `.db` itself —
    /// see `LocalDbBackend::open`). Shared by `project::add`, which writes
    /// this file, and `load_config` in `main.rs`, which reads it back, so
    /// the two halves of this rule can't drift apart.
    pub fn config_path(&self) -> Option<PathBuf> {
        self.place().map(|place| place.config)
    }

    pub fn read_config(&self) -> io::Result<String> {
        self.place()
            .ok_or_else(|| io::Error::other(format!("project `{}` has no config path", self.id)))?
            .read_config()
    }

    pub fn place(&self) -> Option<Place> {
        self.place
            .clone()
            .or_else(|| place_of(self.backend, self.path.as_deref()?))
    }

    pub fn remote_id(&self) -> &str {
        self.remote_project.as_deref().unwrap_or(&self.id)
    }

    pub fn location(&self) -> String {
        let place = match self.backend {
            BackendKind::Remote => format!(
                "{}/v1/projects/{}",
                self.url.as_deref().unwrap_or_default(),
                self.remote_id()
            ),
            BackendKind::Markdown | BackendKind::LocalDb => self
                .place()
                .map(|place| place.store.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        format!("{}:{place}", self.backend.as_str())
    }

    pub fn is_at(&self, other: &Self) -> bool {
        self.location() == other.location()
            && match (self.place(), other.place()) {
                (Some(one), Some(other)) => one.is_same(&other),
                _ => true,
            }
    }

    pub fn config_display(&self) -> String {
        match self.backend {
            BackendKind::Remote => format!(
                "{}/v1/projects/{}/config",
                self.url.as_deref().unwrap_or(""),
                self.remote_id()
            ),
            BackendKind::Markdown | BackendKind::LocalDb => self
                .config_path()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        }
    }
}

impl Registry {
    /// `CADET_HOME`, then `$XDG_CONFIG_HOME/cadet`, then `~/.config/cadet`.
    ///
    /// Deliberately not `directories::ProjectDirs`, which implements Apple's
    /// HIG and resolves to `~/Library/Application Support/cadet` on macOS —
    /// correct for a GUI app, wrong for a CLI. `git`, `gh`, `starship` and
    /// `helix` all use `~/.config` on every platform, and that is where a
    /// user looks for a file they might hand-edit.
    pub fn home() -> PathBuf {
        resolve_home(
            env_dir("CADET_HOME"),
            env_dir("XDG_CONFIG_HOME"),
            std::env::home_dir(),
        )
    }

    pub(crate) fn file(root: &Path) -> PathBuf {
        root.join("config.toml")
    }

    pub fn load() -> std::io::Result<Self> {
        Self::load_from(Self::home())
    }

    pub fn load_from(root: PathBuf) -> std::io::Result<Self> {
        // A link whose target is missing also reads as not found, but it is not an empty registry.
        match Self::file(&root).symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::empty(root)),
            _ => Self::load_existing(root),
        }
    }

    pub fn load_existing(root: PathBuf) -> std::io::Result<Self> {
        let path = Self::file(&root);
        let src = std::fs::read_to_string(&path).map_err(|e| {
            std::io::Error::new(e.kind(), format!("could not read {}: {e}", path.display()))
        })?;
        Self::parse(root, &src)
    }

    fn empty(root: PathBuf) -> Self {
        Registry {
            root,
            projects: vec![],
            sources: vec![],
            sources_error: None,
            default: None,
            project_root: None,
            workflow: None,
            defaults: Default::default(),
            doc: None,
        }
    }

    fn parse(root: PathBuf, src: &str) -> std::io::Result<Self> {
        let path = Self::file(&root);
        let mut reg = Self::empty(root);
        // A malformed registry must never silently become an empty one — that
        // would make every project it lists invisible, including ones that
        // had nothing to do with whatever corrupted the file. Fail loudly
        // and name the file and the problem, the same fix already applied to
        // `high_water` in Task 10.
        let doc: toml_edit::DocumentMut = src.parse().map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("malformed registry at {}: {e}", path.display()),
            )
        })?;
        reg.default = doc
            .get("default")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        reg.project_root = doc
            .get("project_root")
            .and_then(|v| v.as_str())
            .map(PathBuf::from);
        // Validated on load, loudly, for the same reason a malformed registry
        // is: a default workflow that is quietly ignored gets discovered when
        // a project created from it turns out to have the built-in states
        // instead, long after the typo.
        if let Some(item) = doc.get("defaults") {
            reg.defaults = cadet_core::Defaults::from_toml_item(item).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("[defaults] in {}: {e}", path.display()),
                )
            })?;
        }
        if let Some(item) = doc.get("workflow") {
            reg.workflow = Some(cadet_core::Workflow::from_toml_item(item).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("[workflow] in {}: {e}", path.display()),
                )
            })?);
        }
        if let Some(tbl) = doc.get("projects").and_then(|p| p.as_table_like()) {
            for (id, item) in tbl.iter() {
                let backend = match item.get("backend").and_then(|v| v.as_str()) {
                    None => BackendKind::Markdown,
                    Some(raw) => BackendKind::parse(raw).ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "project `{id}` in {}: unknown backend `{raw}` — expected `markdown`, `local-db`, or `remote`",
                                path.display()
                            ),
                        )
                    })?,
                };
                let dirs = item
                    .get("dirs")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str())
                            .map(PathBuf::from)
                            .collect()
                    })
                    .unwrap_or_default();
                match backend {
                    BackendKind::Remote => {
                        let raw_url =
                            item.get("url").and_then(|v| v.as_str()).ok_or_else(|| {
                                std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    format!(
                                        "project `{id}` in {}: remote backend requires `url`",
                                        path.display()
                                    ),
                                )
                            })?;
                        let url =
                            cadet_remote_protocol::normalize_base_url(raw_url).map_err(|e| {
                                std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    format!(
                                        "project `{id}` in {}: invalid `url`: {e}",
                                        path.display()
                                    ),
                                )
                            })?;
                        let remote_project = match item.get("remote_project") {
                            None => None,
                            Some(v) => {
                                let raw = v.as_str().ok_or_else(|| {
                                    std::io::Error::new(
                                        std::io::ErrorKind::InvalidData,
                                        format!(
                                            "project `{id}` in {}: `remote_project` must be a string",
                                            path.display()
                                        ),
                                    )
                                })?;
                                cadet_remote_protocol::validate_project_id(raw).map_err(|e| {
                                    std::io::Error::new(
                                        std::io::ErrorKind::InvalidData,
                                        format!("project `{id}` in {}: {e}", path.display()),
                                    )
                                })?;
                                Some(raw.to_string())
                            }
                        };
                        let token_env = match item.get("token_env") {
                            None => None,
                            Some(v) => {
                                let raw = v.as_str().ok_or_else(|| {
                                    std::io::Error::new(
                                        std::io::ErrorKind::InvalidData,
                                        format!(
                                            "project `{id}` in {}: `token_env` must be a string",
                                            path.display()
                                        ),
                                    )
                                })?;
                                validate_token_env(raw).map_err(|e| {
                                    std::io::Error::new(
                                        std::io::ErrorKind::InvalidData,
                                        format!("project `{id}` in {}: {e}", path.display()),
                                    )
                                })?;
                                Some(raw.to_string())
                            }
                        };
                        reg.projects.push(Project {
                            id: id.to_string(),
                            path: None,
                            place: None,
                            backend,
                            url: Some(url),
                            remote_project,
                            token_env,
                            source: None,
                            dirs,
                        });
                    }
                    BackendKind::Markdown | BackendKind::LocalDb => {
                        if let Some(p) = item.get("path").and_then(|v| v.as_str()) {
                            reg.projects.push(Project {
                                id: id.to_string(),
                                path: Some(PathBuf::from(p)),
                                place: place_of(backend, Path::new(p)),
                                backend,
                                url: None,
                                remote_project: None,
                                token_env: None,
                                source: None,
                                dirs,
                            });
                        }
                    }
                }
            }
        }
        (reg.sources, reg.sources_error) = parse_sources(&doc, &path);
        reg.doc = Some(doc);
        Ok(reg)
    }

    /// Replaces an existing project entry with the same id rather than
    /// appending a duplicate. `Registry::save` writes one TOML table per
    /// entry in `self.projects`; two entries sharing an id would serialize
    /// as two `[projects.<id>]` tables, which is invalid TOML and corrupts
    /// the file the moment `load` tries to parse it back.
    pub fn upsert_project(&mut self, project: Project) {
        if let Some(existing) = self.projects.iter_mut().find(|p| p.id == project.id) {
            *existing = project;
        } else {
            self.projects.push(project);
        }
    }

    /// Built with `toml_edit`, never string formatting: a vault path
    /// containing a quote or a backslash — or a project id that needs a
    /// quoted key — would otherwise produce a file `load` correctly refuses
    /// to parse, locking the user out of every project at once. This is the
    /// one piece of local state that is not disposable.
    ///
    /// Mutates the `DocumentMut` `load_from` parsed (falling back to a fresh
    /// one only when there was nothing to load), rather than building a new
    /// document from scratch, so unknown top-level keys and unknown keys
    /// inside a `[projects.x]` table — content written by a newer binary
    /// this one doesn't understand — survive a load/save round trip instead
    /// of being silently erased. Reinserting a project id overwrites its
    /// `path` in place, so two entries sharing one id can never render as
    /// two `[projects.<id>]` tables.
    pub fn save(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        let mut doc = self.doc.clone().unwrap_or_default();

        match &self.default {
            Some(d) => doc["default"] = toml_edit::value(d.as_str()),
            None => {
                doc.remove("default");
            }
        }
        match &self.project_root {
            Some(pr) => doc["project_root"] = toml_edit::value(pr.to_string_lossy().as_ref()),
            None => {
                doc.remove("project_root");
            }
        }
        if self.defaults.is_empty() {
            doc.remove("defaults");
        } else {
            if !matches!(doc.get("defaults"), Some(item) if item.is_table()) {
                doc["defaults"] = toml_edit::Item::Table(toml_edit::Table::new());
            }
            self.defaults.write_into(
                doc["defaults"]
                    .as_table_mut()
                    .expect("just ensured this is a table"),
            );
        }
        match &self.workflow {
            Some(wf) => {
                if !matches!(doc.get("workflow"), Some(item) if item.is_table()) {
                    doc["workflow"] = toml_edit::Item::Table(toml_edit::Table::new());
                }
                wf.write_into(
                    doc["workflow"]
                        .as_table_mut()
                        .expect("just ensured this is a table"),
                );
            }
            None => {
                doc.remove("workflow");
            }
        }

        let has_projects_table = matches!(doc.get("projects"), Some(item) if item.is_table());
        if !has_projects_table {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            doc["projects"] = toml_edit::Item::Table(t);
        }
        let projects = doc["projects"]
            .as_table_mut()
            .expect("just ensured this is a table");

        let keep: Vec<&str> = self.projects.iter().map(|p| p.id.as_str()).collect();
        let stale: Vec<String> = projects
            .iter()
            .map(|(id, _)| id.to_string())
            .filter(|id| !keep.contains(&id.as_str()))
            .collect();
        for id in &stale {
            projects.remove(id);
        }
        for p in &self.projects {
            match projects.get_mut(&p.id).and_then(|item| item.as_table_mut()) {
                Some(existing) => write_project_entry(existing, p),
                None => {
                    let mut entry = toml_edit::Table::new();
                    write_project_entry(&mut entry, p);
                    projects.insert(&p.id, toml_edit::Item::Table(entry));
                }
            }
        }

        replace_file(&Self::file(&self.root), &doc.to_string(), false)
    }

    pub fn project_root(&self) -> Option<&Path> {
        self.project_root.as_deref()
    }

    pub fn set_project_root(&mut self, p: PathBuf) {
        self.project_root = Some(p);
    }

    pub fn set_default(&mut self, id: &str) -> Result<(), String> {
        if self.find(id).is_none() && self.split_source_id(id).is_none() {
            return Err(format!(
                "unknown project `{id}` — configured project(s): {}",
                self.known_projects()
            ));
        }
        self.default = Some(id.to_string());
        Ok(())
    }

    /// A comma-separated list of every configured project id, or `(none)` —
    /// shared by every "unknown project" error so a typo always comes back
    /// with the same list a user could have checked with `cadet project`.
    pub fn known_projects(&self) -> String {
        if self.projects.is_empty() {
            return "(none)".to_string();
        }
        self.projects
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Clearing the default matters as much as removing the entry: a dangling
    /// `default` makes every later command fail with "no default project set",
    /// and there is no command that repairs it.
    pub fn remove_project(&mut self, id: &str) -> bool {
        let before = self.projects.len();
        self.projects.retain(|p| p.id != id);
        if self.projects.len() == before {
            return false;
        }
        if self.default.as_deref() == Some(id) {
            self.default = self.projects.first().map(|p| p.id.clone());
        }
        true
    }

    pub fn find(&self, id: &str) -> Option<&Project> {
        self.projects.iter().find(|p| p.id == id)
    }

    /// The registry default, and only that. `--project` and `CADET_PROJECT`
    /// are resolved by the caller (see `main.rs`) so that both spellings of
    /// "select this project" run through one lookup with one error, instead
    /// of the env spelling falling through to "no default project set" —
    /// which is false when a default is set, and names the wrong thing to
    /// fix.
    pub fn default_project(&self) -> Option<&Project> {
        self.find(self.default.as_deref()?)
    }

    pub fn lock_tasks(
        &self,
        project: &Project,
        on_wait: impl FnOnce(Duration),
    ) -> std::io::Result<std::fs::File> {
        self.lock_tasks_for(project, LOCK_WAIT_LIMIT, on_wait)
    }

    pub fn lock_tasks_for(
        &self,
        project: &Project,
        limit: Duration,
        on_wait: impl FnOnce(Duration),
    ) -> std::io::Result<std::fs::File> {
        let lock = lock_project_for(&self.root, &project.id, limit, on_wait)?;
        self.check_unmoved(&project.id, Some(project))?;
        Ok(lock)
    }

    pub fn lock_tasks_shared(
        &self,
        project: &Project,
        on_wait: impl FnOnce(Duration),
    ) -> std::io::Result<std::fs::File> {
        self.lock_tasks_shared_for(project, LOCK_WAIT_LIMIT, on_wait)
    }

    pub fn lock_tasks_shared_for(
        &self,
        project: &Project,
        limit: Duration,
        on_wait: impl FnOnce(Duration),
    ) -> std::io::Result<std::fs::File> {
        let lock = lock_project_shared_for(&self.root, &project.id, limit, on_wait)?;
        self.check_unmoved(&project.id, Some(project))?;
        Ok(lock)
    }

    pub fn project_location(&self, project: &Project) -> String {
        if project.backend == BackendKind::Remote
            && let Some(source_name) = project.source.as_deref()
            && let Ok(config) = self.source(source_name)
            && (config.kind != crate::CADET_SOURCE || config.account.is_some())
        {
            let endpoint = config.endpoint();
            let remote_id = project.remote_id();
            let (acct_tag, acct_val) = match config.account.as_deref() {
                Some(acct) => ("explicit", acct),
                None => ("legacy", ""),
            };
            return format!(
                "source:v1:{}={}:{}={}:{}={}:{}={}:{}={}",
                config.kind.len(),
                config.kind,
                acct_tag.len(),
                acct_tag,
                acct_val.len(),
                acct_val,
                endpoint.len(),
                endpoint,
                remote_id.len(),
                remote_id,
            );
        }
        project.location()
    }

    pub fn check_unmoved(&self, id: &str, seen: Option<&Project>) -> std::io::Result<()> {
        let now = Self::load_from(self.root.clone())?;
        let current = match seen.and_then(|project| project.source.as_deref()) {
            Some(source) if now.find(id).is_none() => id
                .split_once('/')
                .and_then(|(_, project)| now.source_project(source, project).ok()),
            _ => now.find(id).cloned(),
        };
        let unmoved = match (&current, seen) {
            (Some(now_proj), Some(seen_proj)) => {
                now.project_location(now_proj) == self.project_location(seen_proj)
                    && match (now_proj.place(), seen_proj.place()) {
                        (Some(one), Some(other)) => one.is_same(&other),
                        _ => true,
                    }
            }
            (now, seen) => now.is_none() && seen.is_none(),
        };
        if unmoved {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "project `{id}` was added, moved or removed by another command — check `cadet project \
             ls` and run this again"
        )))
    }

    // Every save goes through here: writing back a copy read earlier would undo what other
    // commands have registered since.
    pub fn update<T>(
        &mut self,
        change: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        self.update_with_rollback(change, || {})
    }

    pub fn update_with_rollback<T>(
        &mut self,
        change: impl FnOnce(&mut Self) -> Result<T, String>,
        on_err: impl FnOnce(),
    ) -> Result<T, String> {
        let (_lock, mut current) = self.lock_current()?;
        match change(&mut current).and_then(|result| {
            current.save().map_err(|e| e.to_string())?;
            Ok(result)
        }) {
            Ok(result) => {
                *self = current;
                Ok(result)
            }
            Err(err) => {
                on_err();
                Err(err)
            }
        }
    }

    // For a change to credentials.toml that depends on config.toml and leaves it as it is.
    pub fn with_current<T>(
        &self,
        run: impl FnOnce(&Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let (_lock, current) = self.lock_current()?;
        run(&current)
    }

    fn lock_current(&self) -> Result<(std::fs::File, Self), String> {
        let lock = lock_file(&self.root, "registry", |_| {})
            .map_err(|e| e.to_string())?
            .ok_or("the project registry is still locked; run this again")?;
        let current = Self::load_from(self.root.clone()).map_err(|e| e.to_string())?;
        Ok((lock, current))
    }

    pub fn index_path(&self) -> PathBuf {
        self.root.join("index.db")
    }
}

pub const PROJECT_LOCK_WAIT_LIMIT: Duration = Duration::from_secs(10);
const LOCK_WAIT_LIMIT: Duration = PROJECT_LOCK_WAIT_LIMIT;
const TRANSFER_LOCK_WAIT_LIMIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq)]
enum LockMode {
    Exclusive,
    Shared,
}

const SHARED_TICKET_SUFFIX: &str = "-r";

fn is_shared_ticket(name: &str) -> bool {
    name.ends_with(SHARED_TICKET_SUFFIX)
}

fn try_lock_mode(file: &std::fs::File, mode: LockMode) -> Result<(), TryLockError> {
    match mode {
        LockMode::Exclusive => file.try_lock(),
        LockMode::Shared => file.try_lock_shared(),
    }
}

pub fn lock_project(
    home: &Path,
    id: &str,
    on_wait: impl FnOnce(Duration),
) -> std::io::Result<std::fs::File> {
    lock_project_for(home, id, LOCK_WAIT_LIMIT, on_wait)
}

pub fn lock_project_shared(
    home: &Path,
    id: &str,
    on_wait: impl FnOnce(Duration),
) -> std::io::Result<std::fs::File> {
    lock_project_shared_for(home, id, LOCK_WAIT_LIMIT, on_wait)
}

pub fn lock_transfer(
    home: &Path,
    on_wait: impl FnOnce(Duration),
) -> std::io::Result<std::fs::File> {
    lock_transfer_for(home, TRANSFER_LOCK_WAIT_LIMIT, on_wait)
}

pub fn lock_transfer_for(
    home: &Path,
    limit: Duration,
    on_wait: impl FnOnce(Duration),
) -> std::io::Result<std::fs::File> {
    lock_file_for(home, "transfer", limit, on_wait)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "transfer lock is still held by another Cadet command; retry when it finishes",
        )
    })
}

pub fn lock_parent_links(
    home: &Path,
    on_wait: impl FnOnce(Duration),
) -> std::io::Result<std::fs::File> {
    lock_parent_links_for(home, LOCK_WAIT_LIMIT, on_wait)
}

pub fn lock_parent_links_for(
    home: &Path,
    limit: Duration,
    on_wait: impl FnOnce(Duration),
) -> std::io::Result<std::fs::File> {
    lock_file_for(home, "parent-links", limit, on_wait)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "parent-link lock is still held by another Cadet command; retry when it finishes",
        )
    })
}

pub fn lock_project_for(
    home: &Path,
    id: &str,
    limit: Duration,
    on_wait: impl FnOnce(Duration),
) -> std::io::Result<std::fs::File> {
    let name = blake3::hash(id.as_bytes()).to_hex();
    lock_file_for_mode(home, name.as_str(), limit, LockMode::Exclusive, on_wait)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("project `{id}` is still locked; retry when the other Cadet command finishes"),
        )
    })
}

pub fn lock_project_shared_for(
    home: &Path,
    id: &str,
    limit: Duration,
    on_wait: impl FnOnce(Duration),
) -> std::io::Result<std::fs::File> {
    let name = blake3::hash(id.as_bytes()).to_hex();
    lock_file_for_mode(home, name.as_str(), limit, LockMode::Shared, on_wait)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("project `{id}` is still locked; retry when the other Cadet command finishes"),
        )
    })
}

fn lock_file(
    home: &Path,
    name: &str,
    on_wait: impl FnOnce(Duration),
) -> std::io::Result<Option<std::fs::File>> {
    lock_file_for(home, name, LOCK_WAIT_LIMIT, on_wait)
}

fn lock_file_for(
    home: &Path,
    name: &str,
    wait_limit: Duration,
    on_wait: impl FnOnce(Duration),
) -> std::io::Result<Option<std::fs::File>> {
    lock_file_for_mode(home, name, wait_limit, LockMode::Exclusive, on_wait)
}

const HEAD_POLL_INITIAL: Duration = Duration::from_millis(1);
const HEAD_POLL_INTERVAL: Duration = Duration::from_millis(15);
const WAITER_POLL_INITIAL: Duration = Duration::from_millis(2);
const WAITER_POLL_INTERVAL: Duration = Duration::from_millis(30);
const QUEUE_STALL_GRACE: Duration = Duration::from_millis(500);
static NEXT_TICKET_SEQ: AtomicU64 = AtomicU64::new(0);

struct QueueTicket {
    name: String,
    path: PathBuf,
    queue_dir: PathBuf,
    file: Option<std::fs::File>,
}

impl QueueTicket {
    fn acquire(queue_dir: &Path, mode: LockMode) -> io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let pid = std::process::id();
        let seq = NEXT_TICKET_SEQ.fetch_add(1, Ordering::Relaxed);
        let suffix = match mode {
            LockMode::Exclusive => "",
            LockMode::Shared => SHARED_TICKET_SUFFIX,
        };
        let name = format!("{nanos:016x}-{pid:08x}-{seq:016x}{suffix}");
        let ticket_path = queue_dir.join(&name);
        let tmp_path = queue_dir.join(format!(".tmp-{pid:08x}-{seq:016x}"));

        for attempt in 0..8 {
            std::fs::create_dir_all(queue_dir)?;
            let file = match std::fs::File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&tmp_path)
            {
                Ok(file) => file,
                Err(err)
                    if (err.kind() == io::ErrorKind::NotFound
                        || err.kind() == io::ErrorKind::AlreadyExists)
                        && attempt < 7 =>
                {
                    let _ = std::fs::remove_file(&tmp_path);
                    continue;
                }
                Err(err) => return Err(err),
            };
            // Lock before rename so no live ticket ever exists unlocked in the queue dir.
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    let _ = std::fs::remove_file(&tmp_path);
                    if attempt < 7 {
                        continue;
                    }
                    return Err(io::Error::other(
                        "unexpected lock contention on staging ticket",
                    ));
                }
                Err(TryLockError::Error(err)) => {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(err);
                }
            }
            if let Err(err) = std::fs::rename(&tmp_path, &ticket_path) {
                let _ = std::fs::remove_file(&tmp_path);
                if err.kind() == io::ErrorKind::NotFound && attempt < 7 {
                    continue;
                }
                return Err(err);
            }
            return Ok(Self {
                name,
                path: ticket_path,
                queue_dir: queue_dir.to_path_buf(),
                file: Some(file),
            });
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "queue directory vanished while creating ticket",
        ))
    }
}

impl Drop for QueueTicket {
    fn drop(&mut self) {
        // Unlink while still holding LOCK_EX so cleaners never race with a live ticket.
        let _ = std::fs::remove_file(&self.path);
        drop(self.file.take());
        let _ = sweep_dead_entries(&self.queue_dir);
    }
}

fn try_remove_dead_ticket(path: &Path) -> io::Result<bool> {
    let file = match std::fs::File::options().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(err),
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = std::fs::remove_file(path);
            drop(file);
            Ok(true)
        }
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

fn list_queue_entries(queue_dir: &Path) -> io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(queue_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with('.') {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

fn sweep_dead_entries(queue_dir: &Path) -> io::Result<()> {
    let entries = match std::fs::read_dir(queue_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(".tmp-") || !name.starts_with('.') {
            let _ = try_remove_dead_ticket(&entry.path())?;
        }
    }
    Ok(())
}

fn has_live_waiters(queue_dir: &Path) -> io::Result<bool> {
    let entries = match std::fs::read_dir(queue_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    let mut names = Vec::new();
    let mut has_tmp = false;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(".tmp-") {
            has_tmp = true;
        } else if !name.starts_with('.') {
            names.push(name.to_string());
        }
    }
    if names.is_empty() && !has_tmp {
        return Ok(false);
    }
    names.sort();
    for name in names {
        if !try_remove_dead_ticket(&queue_dir.join(name))? {
            return Ok(true);
        }
    }
    if has_tmp {
        let _ = sweep_dead_entries(queue_dir);
    }
    Ok(false)
}

fn lock_file_polling(
    file: &std::fs::File,
    deadline: Instant,
    wait_limit: Duration,
    mode: LockMode,
    mut on_wait: Option<impl FnOnce(Duration)>,
) -> io::Result<Option<()>> {
    let mut interval = HEAD_POLL_INITIAL;
    loop {
        match try_lock_mode(file, mode) {
            Ok(()) => return Ok(Some(())),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(error),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        if let Some(on_wait) = on_wait.take() {
            on_wait(wait_limit);
        }
        std::thread::sleep(remaining.min(interval));
        interval = (interval * 2).min(WAITER_POLL_INTERVAL);
    }
}

struct StallTracker {
    head: String,
    since: Instant,
    first_free: Option<Instant>,
}

struct ScanAhead {
    own_present: bool,
    first_live_ahead: Option<String>,
    blocking_ahead: usize,
}

fn scan_ahead(queue_dir: &Path, own_name: &str, mode: LockMode) -> io::Result<ScanAhead> {
    let entries = list_queue_entries(queue_dir)?;
    let own_present = entries.iter().any(|name| name == own_name);
    let mut first_live_ahead = None;
    let mut blocking_ahead = 0;
    for name in entries {
        if name.as_str() >= own_name {
            break;
        }
        if !try_remove_dead_ticket(&queue_dir.join(&name))? {
            if first_live_ahead.is_none() {
                first_live_ahead = Some(name.clone());
            }
            if mode == LockMode::Exclusive || !is_shared_ticket(&name) {
                blocking_ahead += 1;
            }
        }
    }
    Ok(ScanAhead {
        own_present,
        first_live_ahead,
        blocking_ahead,
    })
}

fn drop_stalled_head(
    file: &std::fs::File,
    queue_dir: &Path,
    tracker: &mut StallTracker,
) -> io::Result<()> {
    match tracker.first_free {
        None => {
            if tracker.since.elapsed() < QUEUE_STALL_GRACE {
                return Ok(());
            }
            match file.try_lock() {
                Ok(()) => {
                    let _ = file.unlock();
                    tracker.first_free = Some(Instant::now());
                }
                Err(TryLockError::WouldBlock) => tracker.since = Instant::now(),
                Err(TryLockError::Error(error)) => return Err(error),
            }
            Ok(())
        }
        Some(first_free) => {
            if first_free.elapsed() < QUEUE_STALL_GRACE {
                return Ok(());
            }
            match file.try_lock() {
                Ok(()) => {
                    // Only the head is known to be stalled; the waiters behind it keep their places.
                    let _ = std::fs::remove_file(queue_dir.join(&tracker.head));
                    let _ = file.unlock();
                    Ok(())
                }
                Err(TryLockError::WouldBlock) => {
                    tracker.since = Instant::now();
                    tracker.first_free = None;
                    Ok(())
                }
                Err(TryLockError::Error(error)) => Err(error),
            }
        }
    }
}

fn lock_file_for_mode(
    home: &Path,
    name: &str,
    wait_limit: Duration,
    mode: LockMode,
    on_wait: impl FnOnce(Duration),
) -> std::io::Result<Option<std::fs::File>> {
    let dir = home.join("locks");
    std::fs::create_dir_all(&dir)?;
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(name))?;
    let queue_dir = dir.join(format!("{name}.queue"));
    let deadline = Instant::now() + wait_limit;
    let mut on_wait = Some(on_wait);

    let live_waiters = match has_live_waiters(&queue_dir) {
        Ok(live) => live,
        Err(_) => {
            return Ok(
                lock_file_polling(&file, deadline, wait_limit, mode, on_wait)?.map(|()| file),
            );
        }
    };

    if !live_waiters {
        match try_lock_mode(&file, mode) {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }

    if wait_limit.is_zero() {
        return Ok(None);
    }

    if let Some(cb) = on_wait.take() {
        cb(wait_limit);
    }

    let mut ticket = match QueueTicket::acquire(&queue_dir, mode) {
        Ok(ticket) => ticket,
        Err(_) => {
            return Ok(
                lock_file_polling(&file, deadline, wait_limit, mode, on_wait)?.map(|()| file),
            );
        }
    };

    let mut stall: Option<StallTracker> = None;
    let mut head_backoff = HEAD_POLL_INITIAL;
    let mut waiter_backoff = WAITER_POLL_INITIAL;
    let mut last_blocking_ahead: Option<usize> = None;
    loop {
        let scan = match scan_ahead(&queue_dir, &ticket.name, mode) {
            Ok(result) => result,
            Err(_) => {
                drop(ticket);
                return Ok(
                    lock_file_polling(&file, deadline, wait_limit, mode, on_wait)?.map(|()| file),
                );
            }
        };

        if !scan.own_present {
            drop(ticket);
            ticket = match QueueTicket::acquire(&queue_dir, mode) {
                Ok(t) => t,
                Err(_) => {
                    return Ok(
                        lock_file_polling(&file, deadline, wait_limit, mode, on_wait)?
                            .map(|()| file),
                    );
                }
            };
            stall = None;
            head_backoff = HEAD_POLL_INITIAL;
            waiter_backoff = WAITER_POLL_INITIAL;
            last_blocking_ahead = None;
            continue;
        }

        if last_blocking_ahead.is_some_and(|prev| scan.blocking_ahead < prev) {
            head_backoff = HEAD_POLL_INITIAL;
            waiter_backoff = WAITER_POLL_INITIAL;
        }
        last_blocking_ahead = Some(scan.blocking_ahead);

        let poll_interval = if scan.blocking_ahead == 0 {
            stall = None;
            match try_lock_mode(&file, mode) {
                Ok(()) => {
                    drop(ticket);
                    return Ok(Some(file));
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => {
                    drop(ticket);
                    return Err(error);
                }
            }
            let delay = head_backoff;
            head_backoff = (head_backoff * 2).min(HEAD_POLL_INTERVAL);
            delay
        } else {
            let head = scan
                .first_live_ahead
                .as_deref()
                .expect("blocking_ahead > 0 implies at least one live ticket ahead");
            let tracker = match &mut stall {
                Some(t) if t.head == head => t,
                _ => stall.insert(StallTracker {
                    head: head.to_string(),
                    since: Instant::now(),
                    first_free: None,
                }),
            };
            if let Err(error) = drop_stalled_head(&file, &queue_dir, tracker) {
                drop(ticket);
                return Err(error);
            }
            let delay = waiter_backoff;
            waiter_backoff = (waiter_backoff * 2).min(WAITER_POLL_INTERVAL);
            delay
        };

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            drop(ticket);
            return Ok(None);
        }
        std::thread::sleep(remaining.min(poll_interval));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(root: &Path, projects: Vec<Project>, default: Option<&str>) -> Registry {
        Registry {
            root: root.to_path_buf(),
            projects,
            sources: vec![],
            sources_error: None,
            default: default.map(str::to_string),
            project_root: None,
            workflow: None,
            defaults: Default::default(),
            doc: None,
        }
    }

    /// A path containing a quote or a backslash is legal on every filesystem
    /// Cadet targets, and `load` is (correctly) a hard error on a malformed
    /// registry — so an unescaped write here locks the user out of every
    /// project they have, not just this one.
    fn local_project(id: &str, path: impl Into<PathBuf>, backend: BackendKind) -> Project {
        Project {
            id: id.into(),
            path: Some(path.into()),
            place: None,
            backend,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        }
    }

    #[test]
    fn a_path_with_quotes_and_backslashes_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let awkward = PathBuf::from(r#"/tmp/say "hi"\back\slash"#);
        registry(
            dir.path(),
            vec![local_project("personal", &awkward, BackendKind::Markdown)],
            Some("personal"),
        )
        .save()
        .unwrap();

        let loaded = Registry::load_from(dir.path().to_path_buf()).unwrap();
        assert_eq!(loaded.default.as_deref(), Some("personal"));
        assert_eq!(loaded.projects.len(), 1);
        assert_eq!(loaded.projects[0].path.as_deref(), Some(awkward.as_path()));
    }

    #[test]
    fn a_project_id_needing_a_quoted_key_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        registry(
            dir.path(),
            vec![local_project("my project", "/tmp/v", BackendKind::Markdown)],
            None,
        )
        .save()
        .unwrap();

        let loaded = Registry::load_from(dir.path().to_path_buf()).unwrap();
        assert_eq!(loaded.projects.len(), 1);
        assert_eq!(loaded.projects[0].id, "my project");
    }

    #[test]
    fn a_duplicate_id_is_written_once_with_the_latest_path() {
        let dir = tempfile::tempdir().unwrap();
        registry(
            dir.path(),
            vec![
                local_project("p", "/old", BackendKind::Markdown),
                local_project("p", "/new", BackendKind::Markdown),
            ],
            None,
        )
        .save()
        .unwrap();

        let loaded = Registry::load_from(dir.path().to_path_buf()).unwrap();
        assert_eq!(loaded.projects.len(), 1);
        assert_eq!(loaded.projects[0].path.as_deref(), Some(Path::new("/new")));
    }

    #[test]
    fn project_root_round_trips_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        reg.set_project_root(PathBuf::from("/tmp/notes"));
        reg.save().unwrap();

        let again = Registry::load_from(dir.path().to_path_buf()).unwrap();
        assert_eq!(again.project_root(), Some(Path::new("/tmp/notes")));
    }

    #[test]
    fn removing_the_default_project_promotes_another() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        reg.upsert_project(local_project("a", "/tmp/a", BackendKind::Markdown));
        reg.upsert_project(local_project("b", "/tmp/b", BackendKind::Markdown));
        reg.set_default("a").unwrap();

        assert!(reg.remove_project("a"));
        assert_eq!(reg.default.as_deref(), Some("b"));
        assert_eq!(reg.projects.len(), 1);
    }

    #[test]
    fn removing_the_last_project_clears_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        reg.upsert_project(local_project("only", "/tmp/only", BackendKind::Markdown));
        reg.set_default("only").unwrap();
        assert!(reg.remove_project("only"));
        assert_eq!(reg.default, None);
    }

    #[test]
    fn removing_a_project_that_is_not_there_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        assert!(!reg.remove_project("ghost"));
    }

    #[test]
    fn set_default_rejects_an_unknown_project() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        assert!(reg.set_default("ghost").is_err());
    }

    #[test]
    fn a_path_with_quotes_and_backslashes_round_trips_with_project_root() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        let odd = PathBuf::from(r#"/tmp/say "hi"\back"#);
        reg.upsert_project(local_project("odd", &odd, BackendKind::Markdown));
        reg.save().unwrap();
        let again = Registry::load_from(dir.path().to_path_buf()).unwrap();
        assert_eq!(again.projects[0].path.as_deref(), Some(odd.as_path()));
    }

    /// Guards against a future regression where `load` or `save` starts
    /// globbing `config.toml*` (e.g. to "recover" from a previous crash) and
    /// picks up a leftover temp file from an interrupted `save`. A save that
    /// crashes before its rename must leave the last good `config.toml`
    /// exactly as it was.
    #[test]
    fn a_stale_tmp_file_from_an_interrupted_save_does_not_corrupt_the_real_file() {
        let dir = tempfile::tempdir().unwrap();
        registry(
            dir.path(),
            vec![local_project("a", "/tmp/a", BackendKind::Markdown)],
            Some("a"),
        )
        .save()
        .unwrap();

        // Simulate a crash between the temp write and the rename: a
        // truncated, unparseable `.tmp` sibling left next to a valid file.
        std::fs::write(dir.path().join(".config.toml.tmp.1"), "default = \"a").unwrap();

        let loaded = Registry::load_from(dir.path().to_path_buf()).unwrap();
        assert_eq!(loaded.default.as_deref(), Some("a"));
        assert_eq!(loaded.projects.len(), 1);
        assert_eq!(
            loaded.projects[0].path.as_deref(),
            Some(Path::new("/tmp/a"))
        );
    }

    #[test]
    fn unknown_keys_survive_a_load_save_cycle() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "future_key = \"something\"\n\n[projects.a]\npath = \"/tmp/a\"\nfuture_project_key = \"x\"\n",
        )
        .unwrap();

        let mut reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        reg.upsert_project(local_project("a", "/tmp/a-new", BackendKind::Markdown));
        reg.save().unwrap();

        let raw = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(raw.contains("future_key"), "raw file:\n{raw}");
        assert!(raw.contains("future_project_key"), "raw file:\n{raw}");

        let again = Registry::load_from(dir.path().to_path_buf()).unwrap();
        assert_eq!(again.projects.len(), 1);
        assert_eq!(
            again.projects[0].path.as_deref(),
            Some(Path::new("/tmp/a-new"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_save_goes_through_a_link_and_keeps_the_mode() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let kept = tempfile::tempdir().unwrap();
        let real = kept.path().join("cadet.toml");
        std::fs::write(&real, "# mine\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink(&real, home.path().join("config.toml")).unwrap();

        let mut reg = Registry::load_from(home.path().to_path_buf()).unwrap();
        reg.update(|reg| {
            reg.upsert_project(local_project("a", "/tmp/a", BackendKind::Markdown));
            Ok(())
        })
        .unwrap();

        assert!(home.path().join("config.toml").is_symlink());
        let text = std::fs::read_to_string(&real).unwrap();
        assert!(
            text.contains("# mine") && text.contains("[projects.a]"),
            "{text}"
        );
        assert_eq!(real.metadata().unwrap().permissions().mode() & 0o777, 0o640);
    }

    #[test]
    fn no_temp_file_remains_after_a_successful_save() {
        let dir = tempfile::tempdir().unwrap();
        registry(
            dir.path(),
            vec![local_project("a", "/tmp/a", BackendKind::Markdown)],
            Some("a"),
        )
        .save()
        .unwrap();

        let leftover: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftover.is_empty(), "leftover temp files: {leftover:?}");
    }

    #[test]
    fn cadet_home_wins_over_everything() {
        assert_eq!(
            resolve_home(
                Some(PathBuf::from("/explicit")),
                Some(PathBuf::from("/xdg")),
                Some(PathBuf::from("/home/u")),
            ),
            PathBuf::from("/explicit")
        );
    }

    #[test]
    fn xdg_config_home_is_used_when_cadet_home_is_unset() {
        assert_eq!(
            resolve_home(
                None,
                Some(PathBuf::from("/xdg")),
                Some(PathBuf::from("/home/u"))
            ),
            PathBuf::from("/xdg/cadet")
        );
    }

    #[test]
    fn falls_back_to_dot_config_under_home() {
        assert_eq!(
            resolve_home(None, None, Some(PathBuf::from("/home/u"))),
            PathBuf::from("/home/u/.config/cadet")
        );
    }

    #[test]
    fn with_no_home_at_all_it_stays_relative_rather_than_guessing() {
        assert_eq!(resolve_home(None, None, None), PathBuf::from(".cadet"));
    }

    #[test]
    fn a_blank_env_var_counts_as_unset() {
        // `CADET_HOME=` in a shell profile must not put the registry in $PWD.
        assert_eq!(env_dir("CADET_HOME_DEFINITELY_UNSET_XYZ"), None);
    }

    #[test]
    fn a_project_with_no_backend_key_defaults_to_markdown() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "default = \"a\"\n\n[projects.a]\npath = \"/tmp/a\"\n",
        )
        .unwrap();
        let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        assert_eq!(reg.projects[0].backend, BackendKind::Markdown);
    }

    #[test]
    fn the_backend_kind_round_trips_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        reg.upsert_project(local_project(
            "scratch",
            "/tmp/scratch.db",
            BackendKind::LocalDb,
        ));
        reg.save().unwrap();

        let raw = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(raw.contains("backend = \"local-db\""), "{raw}");

        let again = Registry::load_from(dir.path().to_path_buf()).unwrap();
        assert_eq!(again.projects[0].backend, BackendKind::LocalDb);
    }

    #[test]
    fn remote_project_round_trips_and_omits_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        reg.upsert_project(Project {
            id: "work".into(),
            path: None,
            place: None,
            backend: BackendKind::Remote,
            url: Some("https://cadet.example.com".into()),
            remote_project: Some("team-work".into()),
            token_env: Some("WORK_TOKEN".into()),
            source: None,
            dirs: vec![PathBuf::from("/tmp/repo")],
        });
        reg.save().unwrap();

        let raw = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(raw.contains("backend = \"remote\""), "{raw}");
        assert!(raw.contains("url = \"https://cadet.example.com\""), "{raw}");
        assert!(raw.contains("remote_project = \"team-work\""), "{raw}");
        assert!(raw.contains("token_env = \"WORK_TOKEN\""), "{raw}");
        assert!(!raw.contains("path ="), "{raw}");

        let loaded = Registry::load_from(dir.path().to_path_buf()).unwrap();
        let p = &loaded.projects[0];
        assert_eq!(p.backend, BackendKind::Remote);
        assert_eq!(p.path, None);
        assert_eq!(p.url.as_deref(), Some("https://cadet.example.com"));
        assert_eq!(p.remote_project.as_deref(), Some("team-work"));
        assert_eq!(p.token_env.as_deref(), Some("WORK_TOKEN"));
        assert_eq!(p.remote_id(), "team-work");
    }

    #[test]
    fn remote_project_without_url_fails_loudly() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[projects.work]\nbackend = \"remote\"\n",
        )
        .unwrap();
        let err = Registry::load_from(dir.path().to_path_buf()).unwrap_err();
        assert!(err.to_string().contains("url"), "{err}");
    }

    #[test]
    fn a_registry_with_no_workflow_key_never_grows_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "default = \"a\"\n\n[projects.a]\npath = \"/tmp/a\"\n",
        )
        .unwrap();
        let reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        assert!(reg.workflow.is_none());
        reg.save().unwrap();
        let raw = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(!raw.contains("workflow"), "{raw}");
    }

    #[test]
    fn a_default_workflow_round_trips_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = Registry::load_from(dir.path().to_path_buf()).unwrap();
        let wf = cadet_core::Workflow {
            states: vec!["todo".into(), "blocked".into(), "done".into()],
            initial: "todo".into(),
            terminal: vec!["done".into()],
            transitions: Default::default(),
        };
        reg.workflow = Some(wf.clone());
        reg.save().unwrap();

        let raw = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(raw.contains("[workflow]"), "{raw}");

        let again = Registry::load_from(dir.path().to_path_buf()).unwrap();
        assert_eq!(again.workflow, Some(wf));
    }

    #[test]
    fn a_malformed_default_workflow_is_a_loud_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[workflow]\nstates = [\"todo\"]\ninitial = \"nope\"\n",
        )
        .unwrap();
        let err = Registry::load_from(dir.path().to_path_buf()).unwrap_err();
        assert!(err.to_string().contains("nope"), "{err}");
    }

    #[test]
    fn an_unknown_backend_kind_is_a_loud_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[projects.a]\npath = \"/tmp/a\"\nbackend = \"telepathy\"\n",
        )
        .unwrap();
        let err = Registry::load_from(dir.path().to_path_buf()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("telepathy"),
            "the error must name the value: {msg}"
        );
    }
}
