use cadet_app::{App, AppError, ForeignProjectReader};
use cadet_core::{CoreError, Dependency, DependencyLink, ProjectConfig, Task, TaskKey, TaskUid};
use cadet_registry::{BackendKind, ProjectRename, Registry};
use std::borrow::Cow;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectNames {
    pub id: String,
    rename: ProjectRename,
    prefixes: BTreeMap<String, String>,
}

pub struct ServerKeys {
    prefix: String,
    by_number: BTreeMap<u32, Vec<TaskKey>>,
}

impl ServerKeys {
    pub(crate) fn new(prefix: String, keys: impl Iterator<Item = TaskKey>) -> Self {
        let mut by_number = BTreeMap::<u32, Vec<TaskKey>>::new();
        for key in keys {
            by_number.entry(key.number).or_default().push(key);
        }
        Self { prefix, by_number }
    }

    fn candidates(&self, number: u32) -> &[TaskKey] {
        self.by_number
            .get(&number)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn is_original(&self, key: &TaskKey) -> bool {
        key.prefix == self.prefix || self.candidates(key.number).contains(key)
    }
}

impl ProjectNames {
    pub fn new(reg: &Registry, id: &str) -> Self {
        let mut names = Self {
            id: id.into(),
            ..Default::default()
        };
        if let Some((source, _)) = reg.split_source_id(id) {
            names.rename = reg.project_rename(id).cloned().unwrap_or_default();
            names.prefixes = reg
                .client_prefixes(source)
                .map(|(id, prefix)| (id, prefix.into()))
                .collect();
        } else if reg
            .find(id)
            .is_some_and(|project| project.backend != BackendKind::Remote)
        {
            names.prefixes = reg
                .sources
                .iter()
                .flat_map(|source| reg.client_prefixes(&source.name))
                .map(|(id, prefix)| (id, prefix.into()))
                .collect();
        }
        names
    }

    pub fn all(reg: &Registry) -> Self {
        Self {
            prefixes: reg
                .sources
                .iter()
                .flat_map(|source| reg.client_prefixes(&source.name))
                .map(|(id, prefix)| (id, prefix.into()))
                .collect(),
            ..Default::default()
        }
    }

    pub fn name(&self) -> Option<&str> {
        self.rename.name.as_deref()
    }

    pub fn prefix(&self) -> Option<&str> {
        self.rename.prefix.as_deref()
    }

    pub fn prefix_for(&self, project: &str) -> Option<&str> {
        self.prefixes.get(project).map(String::as_str)
    }

    pub fn has_prefixes(&self) -> bool {
        !self.prefixes.is_empty()
    }

    pub fn display_config(&self, config: &mut ProjectConfig) {
        if let Some(name) = self.name() {
            config.name = name.to_string();
        }
        if let Some(prefix) = self.prefix() {
            config.prefix = prefix.to_string();
        }
    }

    pub fn display_task(&self, task: &mut Task) {
        if self.prefix().is_some() {
            task.key = self.client_key(&task.key).into_owned();
            if let Some(key) = &mut task.renumbered_from {
                *key = self.client_key(key).into_owned();
            }
        }
    }

    pub fn display_dependencies(&self, dependencies: &mut [Dependency]) {
        if self.has_prefixes() {
            for dependency in dependencies {
                dependency.key = self.dependency_key(dependency);
            }
        }
    }

    pub fn client_key<'a>(&self, key: &'a TaskKey) -> Cow<'a, TaskKey> {
        self.client_key_in(&self.id, key)
    }

    pub fn client_key_in<'a>(&self, project: &str, key: &'a TaskKey) -> Cow<'a, TaskKey> {
        match self.prefix_for(project) {
            Some(prefix) if prefix != key.prefix => Cow::Owned(TaskKey::new(prefix, key.number)),
            _ => Cow::Borrowed(key),
        }
    }

    pub fn client_key_text<'a>(&self, project: Option<&str>, raw: &'a str) -> Cow<'a, str> {
        let project = project.unwrap_or(&self.id);
        if self.prefix_for(project).is_some()
            && let Some(key) = TaskKey::parse(raw)
            && let Cow::Owned(shown) = self.client_key_in(project, &key)
        {
            return Cow::Owned(shown.to_string());
        }
        Cow::Borrowed(raw)
    }

    pub fn display_hierarchy_refusal(&self, message: &str) -> String {
        if !self.has_prefixes() {
            return message.to_string();
        }
        message
            .split_inclusive(char::is_whitespace)
            .map(|part| {
                let item =
                    part.trim_end_matches(|c: char| c.is_whitespace() || c == ':' || c == ',');
                let (project, key) = item
                    .rsplit_once('/')
                    .map_or((None, item), |(project, key)| (Some(project), key));
                let qualified = project.map(|project| {
                    if project.contains('/') {
                        project.to_string()
                    } else {
                        let source = self.id.split_once('/').map_or("", |(source, _)| source);
                        format!("{source}/{project}")
                    }
                });
                let shown = self.client_key_text(qualified.as_deref(), key);
                if shown == key {
                    part.to_string()
                } else {
                    format!(
                        "{}{shown}{}",
                        &item[..item.len() - key.len()],
                        &part[item.len()..]
                    )
                }
            })
            .collect()
    }

    pub fn display_error(&self, error: AppError) -> AppError {
        if self.prefix().is_none() {
            return error;
        }
        let keys = |keys: Vec<TaskKey>| {
            keys.into_iter()
                .map(|key| self.client_key(&key).into_owned())
                .collect()
        };
        match error {
            AppError::Core(CoreError::DuplicateKey(key)) => {
                AppError::Core(CoreError::DuplicateKey(self.client_key(&key).into_owned()))
            }
            AppError::Core(CoreError::ForeignKeyPrefix { .. }) => AppError::Refused(
                "this task has an old prefix on the server — correct its key there before editing"
                    .into(),
            ),
            AppError::NoSuchKey(raw) => AppError::NoSuchKey(match TaskKey::parse(&raw) {
                Some(key) => self.client_key(&key).to_string(),
                None => raw,
            }),
            AppError::EditConflict { key, both } => AppError::EditConflict {
                key: self.client_key(&key).into_owned(),
                both,
            },
            AppError::Partial {
                did,
                done,
                left,
                cause,
            } => AppError::Partial {
                did,
                done: keys(done),
                left: keys(left),
                cause: Box::new(self.display_error(*cause)),
            },
            AppError::RefreshWriteFailed { renumbered, cause } => AppError::RefreshWriteFailed {
                renumbered: keys(renumbered),
                cause: Box::new(self.display_error(*cause)),
            },
            other => other,
        }
    }

    pub fn dependency_key(&self, dependency: &Dependency) -> Option<String> {
        let raw = dependency.key.as_ref()?;
        Some(
            self.client_key_text(dependency.project.as_deref(), raw)
                .into_owned(),
        )
    }

    pub fn server_key(
        &self,
        app: &App,
        input: &TaskKey,
        cached_prefix: Option<&str>,
        keys: &mut Option<ServerKeys>,
    ) -> Result<TaskKey, AppError> {
        if !self
            .prefix()
            .is_some_and(|p| p.eq_ignore_ascii_case(&input.prefix))
        {
            return Ok(input.clone());
        }
        let keys = match keys {
            Some(keys) => keys,
            None => {
                let prefix = match cached_prefix {
                    Some(prefix) => prefix.to_string(),
                    None => app.load_cached_project()?.prefix,
                };
                let tasks = app.cached_task_summaries()?;
                keys.insert(ServerKeys::new(
                    prefix,
                    tasks.into_iter().map(|task| task.key),
                ))
            }
        };
        self.server_key_in(&self.id, input, keys)
    }

    pub(crate) fn server_key_in(
        &self,
        project: &str,
        input: &TaskKey,
        keys: &ServerKeys,
    ) -> Result<TaskKey, AppError> {
        let Some(prefix) = self
            .prefix_for(project)
            .filter(|p| p.eq_ignore_ascii_case(&input.prefix))
        else {
            return Ok(input.clone());
        };
        if input.prefix != prefix {
            if keys.is_original(input) {
                return Ok(input.clone());
            }
            return Err(AppError::Dependency(format!(
                "no task with key {input}; did you mean {prefix}-{}?",
                input.number
            )));
        }
        // A server can change its prefix while existing tasks still have the old one.
        match keys.candidates(input.number) {
            [] => Ok(TaskKey::new(&keys.prefix, input.number)),
            [only] => Ok(only.clone()),
            candidates if candidates.contains(input) => Err(AppError::Dependency(format!(
                "{input} matches multiple tasks in `{project}` — choose a different prefix with `cadet source rename {project} --prefix <prefix>` to use the original keys"
            ))),
            candidates => {
                let ways: Vec<_> = candidates
                    .iter()
                    .map(|key| format!("{project}/{key}"))
                    .collect();
                Err(AppError::Dependency(format!(
                    "{input} matches multiple tasks — write {}",
                    ways.join(", ")
                )))
            }
        }
    }

    pub fn is_server_key(
        &self,
        app: &App,
        key: &TaskKey,
        keys: Option<&ServerKeys>,
    ) -> Result<bool, AppError> {
        if self.prefix().is_none() {
            return Ok(false);
        }
        match keys {
            Some(keys) => Ok(keys.is_original(key)),
            None => Ok(app.load_cached_project()?.has_prefix(&key.prefix) || app.has_key(key)?),
        }
    }

    pub fn dependency_link_target(
        &self,
        app: &App,
        project: Option<&str>,
        key: &TaskKey,
        add: bool,
        keys: &mut Option<ServerKeys>,
    ) -> Result<DependencyLink, AppError> {
        if app
            .foreign_reader()
            .is_some_and(|reader| reader.source_name().is_some())
        {
            return self
                .dependency_target(app, project, key, add, keys)
                .map(DependencyLink::local);
        }
        resolve_dependency_link(app, project, key, add)
    }

    pub fn dependency_target(
        &self,
        app: &App,
        project: Option<&str>,
        key: &TaskKey,
        add: bool,
        keys: &mut Option<ServerKeys>,
    ) -> Result<TaskUid, AppError> {
        let Some(reader) = app.foreign_reader().filter(|_| self.has_prefixes()) else {
            return resolve_dependency(app, project, key, add);
        };
        let Some(source) = reader.source_name() else {
            return resolve_dependency(app, project, key, add);
        };
        let id = match project {
            Some(id) if !id.contains('/') => format!("{source}/{id}"),
            Some(id) => id.to_string(),
            None => self.dependency_project(app, reader, source, key)?,
        };
        if project.is_none()
            && let Some(prefix) = self.prefix_for(&id)
            && key.prefix != prefix
        {
            return Err(AppError::Dependency(format!(
                "no task with key {key}; did you mean {prefix}-{}?",
                key.number
            )));
        }
        if id == self.id {
            let key = self.server_key(app, key, None, keys)?;
            return resolve_dependency(app, Some(&id), &key, add);
        }
        resolve_dependency(app, Some(&id), key, add)
    }

    fn dependency_project(
        &self,
        app: &App,
        reader: &dyn ForeignProjectReader,
        source: &str,
        key: &TaskKey,
    ) -> Result<String, AppError> {
        let own = match self.prefix() {
            Some(prefix) => prefix.eq_ignore_ascii_case(&key.prefix),
            None => {
                app.load_cached_project()?
                    .has_prefix_ignore_case(&key.prefix)
                    || app.has_key(key)?
            }
        };
        let projects = if own {
            reader.cached_source_projects()?
        } else {
            reader.other_projects()?
        };
        let mut matches: Vec<String> = projects
            .into_iter()
            .filter(|project| {
                project.id != self.id
                    && match self.prefix_for(&project.id) {
                        Some(prefix) => prefix.eq_ignore_ascii_case(&key.prefix),
                        None => project.has_prefix_ignore_case(&key.prefix),
                    }
            })
            .map(|project| project.id)
            .collect();
        if own {
            matches.push(self.id.clone());
        }
        match matches.as_slice() {
            [] if self.prefix().is_none() => Ok(self.id.clone()),
            [] => Err(AppError::Dependency(format!(
                "{key} does not match any project source `{source}` shows"
            ))),
            [only] => Ok(only.clone()),
            _ => {
                let ways: Vec<_> = matches.iter().map(|id| format!("{id}/{key}")).collect();
                Err(AppError::Dependency(format!(
                    "{key} matches multiple projects — write {}",
                    ways.join(", ")
                )))
            }
        }
    }
}

fn resolve_dependency(
    app: &App,
    project: Option<&str>,
    key: &TaskKey,
    add: bool,
) -> Result<TaskUid, AppError> {
    match (project, add) {
        (Some(id), true) => app.dependency_target_in_project(id, key),
        (Some(id), false) => app.dependency_target_in_project_for_remove(id, key),
        (None, true) => app.dependency_target(key),
        (None, false) => app.dependency_target_for_remove(key),
    }
}

fn resolve_dependency_link(
    app: &App,
    project: Option<&str>,
    key: &TaskKey,
    add: bool,
) -> Result<DependencyLink, AppError> {
    match (project, add) {
        (Some(id), true) => app.dependency_link_target_in_project(id, key),
        (Some(id), false) => app.dependency_link_target_in_project_for_remove(id, key),
        (None, true) => app.dependency_link_target(key),
        (None, false) => app.dependency_link_target_for_remove(key),
    }
}
