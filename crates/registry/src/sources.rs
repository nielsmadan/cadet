use crate::{BackendKind, FilterDecision, Project, ProjectFilter, Registry, validate_token_env};
use cadet_remote_protocol::{normalize_base_url, validate_project_id};
use std::collections::BTreeMap;
use std::path::Path;
use toml_edit::{Item, TableLike};

pub const CADET_SOURCE: &str = "cadet";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectRename {
    pub prefix: Option<String>,
    pub name: Option<String>,
}

impl ProjectRename {
    pub fn validate_prefix(prefix: &str) -> Result<(), String> {
        if prefix.trim().is_empty() {
            return Err("`prefix` must not be empty".into());
        }
        if prefix
            .chars()
            .any(|c| c == '/' || c.is_whitespace() || c.is_control())
        {
            return Err("use a prefix without `/`, whitespace or control characters".into());
        }
        Ok(())
    }
}

pub fn validate_source_type(kind: &str) -> Result<(), String> {
    if kind.is_empty()
        || kind.len() > 64
        || !kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        || !kind
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return Err(format!(
            "invalid source `type` `{kind}` — use lowercase ASCII letters, digits, `-` or `_`"
        ));
    }
    Ok(())
}

pub fn validate_source_account(account: &str) -> Result<String, String> {
    let trimmed = account.trim();
    if trimmed.is_empty() || trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
        return Err("`account` must be a non-empty string without control characters".into());
    }
    Ok(trimmed.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceConfig {
    pub kind: String,
    pub url: Option<String>,
    pub account: Option<String>,
    pub projects: Option<Vec<String>>,
    pub exclude: Vec<String>,
    pub token_env: Option<String>,
    pub renames: BTreeMap<String, ProjectRename>,
}

pub type CadetSource = SourceConfig;

impl SourceConfig {
    pub fn cadet(url: impl Into<String>) -> Self {
        Self {
            kind: CADET_SOURCE.to_string(),
            url: Some(url.into()),
            account: None,
            projects: None,
            exclude: Vec::new(),
            token_env: None,
            renames: BTreeMap::new(),
        }
    }

    pub fn endpoint(&self) -> &str {
        self.url.as_deref().unwrap_or("")
    }

    pub fn filter(&self) -> Result<ProjectFilter, String> {
        ProjectFilter::parse(
            self.projects.as_deref(),
            (!self.exclude.is_empty()).then_some(self.exclude.as_slice()),
        )
    }

    pub fn offers(&self, project: &str) -> bool {
        self.filter().is_ok_and(|filter| filter.matches(project))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub name: String,
    pub config: Result<SourceConfig, String>,
}

pub fn validate_source_name(name: &str) -> Result<(), String> {
    validate_project_id(name).map_err(|_| {
        format!(
            "invalid source name `{name}` — use up to 64 ASCII letters, digits, `-`, `_` or `.`"
        )
    })
}

pub(crate) fn parse_sources(
    doc: &toml_edit::DocumentMut,
    path: &Path,
) -> (Vec<Source>, Option<String>) {
    let Some(item) = doc.get("sources") else {
        return (Vec::new(), None);
    };
    let Some(table) = item.as_table_like() else {
        return (
            Vec::new(),
            Some(format!(
                "`sources` in {} must hold one `[sources.<name>]` table per source",
                path.display()
            )),
        );
    };
    let sources = table
        .iter()
        .map(|(name, item)| Source {
            name: name.to_string(),
            config: parse_source(name, item)
                .map_err(|e| format!("source `{name}` in {}: {e}", path.display())),
        })
        .collect();
    (sources, None)
}

fn text<'a>(table: &'a dyn TableLike, key: &str) -> Result<Option<&'a str>, String> {
    table
        .get(key)
        .map(|v| {
            v.as_str()
                .ok_or_else(|| format!("`{key}` must be a string"))
        })
        .transpose()
}

fn parse_renames(item: Option<&Item>) -> Result<BTreeMap<String, ProjectRename>, String> {
    let Some(item) = item else {
        return Ok(BTreeMap::new());
    };
    let renames = item.as_table_like().ok_or("`rename` must be a table")?;
    renames
        .iter()
        .map(|(id, item)| {
            validate_project_id(id)?;
            let table = item
                .as_table_like()
                .ok_or_else(|| format!("`rename.{id}` must be a table"))?;
            let parse = || -> Result<ProjectRename, String> {
                let prefix = text(table, "prefix")?;
                if let Some(prefix) = prefix {
                    ProjectRename::validate_prefix(prefix)?;
                }
                let name = text(table, "name")?.map(str::trim);
                if name == Some("") {
                    return Err("`name` must not be empty".into());
                }
                Ok(ProjectRename {
                    prefix: prefix.map(str::to_string),
                    name: name.map(str::to_string),
                })
            };
            parse()
                .map(|rename| (id.to_string(), rename))
                .map_err(|e| format!("`rename.{id}`: {e}"))
        })
        .collect()
}

fn parse_source(name: &str, item: &Item) -> Result<SourceConfig, String> {
    validate_source_name(name)?;
    let table = item.as_table_like().ok_or("must be a table")?;
    let kind = match text(table, "type")? {
        Some(raw) => {
            validate_source_type(raw)?;
            raw.to_string()
        }
        None => return Err(format!("missing `type` — expected `{CADET_SOURCE}`")),
    };
    if table.contains_key("token") {
        return Err(format!(
            "tokens do not belong in config.toml — remove `token` and run `cadet source token {name}`"
        ));
    }
    let url = match text(table, "url")? {
        Some(raw) => Some(normalize_base_url(raw).map_err(|e| format!("invalid `url`: {e}"))?),
        None if kind == CADET_SOURCE => return Err("missing `url`".into()),
        None => None,
    };
    let account = text(table, "account")?
        .map(validate_source_account)
        .transpose()?;
    let token_env = text(table, "token_env")?
        .map(validate_token_env)
        .transpose()?;
    let filter = ProjectFilter::parse_toml(table.get("projects"), table.get("exclude"))?;
    Ok(SourceConfig {
        kind,
        url,
        account,
        projects: filter.project_patterns(),
        exclude: filter.exclude_patterns(),
        token_env,
        renames: parse_renames(table.get("rename"))?,
    })
}

fn set(table: &mut dyn TableLike, key: &str, value: Option<toml_edit::Value>) {
    let Some(mut value) = value else {
        table.remove(key);
        return;
    };
    if let Some(now) = table.get(key).and_then(Item::as_value) {
        *value.decor_mut() = now.decor().clone();
    }
    table.insert(key, Item::Value(value));
}

impl Registry {
    pub fn check_renames(&self) -> Result<(), String> {
        let Some(sources) = self
            .doc
            .as_ref()
            .and_then(|doc| doc.get("sources"))
            .and_then(Item::as_table_like)
        else {
            return Ok(());
        };
        for source in &self.sources {
            if let Err(error) = &source.config
                && sources
                    .get(&source.name)
                    .and_then(Item::as_table_like)
                    .is_some_and(|table| table.contains_key("rename"))
            {
                return Err(error.clone());
            }
        }
        Ok(())
    }

    pub fn project_rename(&self, id: &str) -> Option<&ProjectRename> {
        let (source, project) = self.split_source_id(id)?;
        let config = self.source(source).ok()?;
        config
            .renames
            .get(project)
            .filter(|_| config.offers(project))
    }

    pub fn client_prefix(&self, id: &str) -> Option<&str> {
        self.project_rename(id)?.prefix.as_deref()
    }

    pub fn client_prefixes<'a>(
        &'a self,
        source: &'a str,
    ) -> impl Iterator<Item = (String, &'a str)> {
        self.source(source).into_iter().flat_map(move |config| {
            config.renames.keys().filter_map(move |project| {
                let id = format!("{source}/{project}");
                self.client_prefix(&id).map(|prefix| (id, prefix))
            })
        })
    }

    pub fn put_rename(&mut self, id: &str, rename: &ProjectRename) -> Result<(), String> {
        let (source, project) = id.split_once('/').ok_or("expected <source>/<project>")?;
        validate_project_id(project)?;
        let config = self.source(source)?;
        if self.find(id).is_some() {
            return Err(format!("`{id}` is a local project"));
        }
        let before = config.renames.get(project).cloned().unwrap_or_default();
        if before == *rename {
            return Ok(());
        }
        let path = Self::file(&self.root);
        let doc = self.doc.as_mut().ok_or("missing config.toml")?;
        let table = doc["sources"][source]
            .as_table_like_mut()
            .ok_or("missing source table")?;
        let renames = subtable(table, "rename")?;
        let entry = subtable(renames, project)?;
        if before.prefix != rename.prefix {
            set(entry, "prefix", rename.prefix.as_deref().map(Into::into));
        }
        if before.name != rename.name {
            set(entry, "name", rename.name.as_deref().map(Into::into));
        }
        if entry.is_empty() {
            renames.remove(project);
        }
        if renames.is_empty() {
            table.remove("rename");
        }
        (self.sources, self.sources_error) = parse_sources(doc, &path);
        self.source(source).map(|_| ())
    }

    pub fn source(&self, name: &str) -> Result<&CadetSource, String> {
        match self.sources.iter().find(|source| source.name == name) {
            Some(source) => source.config.as_ref().map_err(Clone::clone),
            None => Err(self.sources_error.clone().unwrap_or_else(|| {
                let names: Vec<&str> = self.sources.iter().map(|s| s.name.as_str()).collect();
                let known = if names.is_empty() {
                    "(none)".to_string()
                } else {
                    names.join(", ")
                };
                format!("unknown source `{name}` — configured source(s): {known}")
            })),
        }
    }

    pub fn has_source(&self, name: &str) -> bool {
        self.sources.iter().any(|source| source.name == name)
    }

    // A local project may have an id with a slash; it wins over a source's project of that id.
    pub fn split_source_id<'a>(&self, id: &'a str) -> Option<(&'a str, &'a str)> {
        id.split_once('/')
            .filter(|(source, _)| self.has_source(source) && self.find(id).is_none())
    }

    pub fn source_project(&self, source: &str, project: &str) -> Result<Project, String> {
        let config = self.source(source)?;
        validate_project_id(project)?;
        let filter = config.filter()?;
        match filter.decision(project) {
            FilterDecision::Included => {}
            FilterDecision::Excluded { pattern } => {
                return Err(format!(
                    "source `{source}` hides `{project}` via `exclude` (`{pattern}`) in config.toml"
                ));
            }
            FilterDecision::NotIncluded => {
                return Err(format!(
                    "source `{source}` is limited to {} by `projects` in config.toml",
                    config.projects.as_deref().unwrap_or_default().join(", ")
                ));
            }
        }
        Ok(Project {
            id: format!("{source}/{project}"),
            path: None,
            place: None,
            backend: BackendKind::Remote,
            url: config.url.clone(),
            remote_project: Some(project.to_string()),
            token_env: config.token_env.clone(),
            source: Some(source.to_string()),
            dirs: Vec::new(),
        })
    }

    pub fn local_ids_under(&self, source: &str) -> Vec<&str> {
        self.projects
            .iter()
            .map(|project| project.id.as_str())
            .filter(|id| id.split_once('/').is_some_and(|(name, _)| name == source))
            .collect()
    }

    pub fn check_new_id(&self, id: &str) -> Result<(), String> {
        match self.split_source_id(id) {
            Some((source, _)) => Err(format!(
                "`{id}` would hide a project of source `{source}` — choose an id that does not start with `{source}/`"
            )),
            None => Ok(()),
        }
    }

    pub fn put_source(
        &mut self,
        name: &str,
        source: &CadetSource,
        replace: bool,
    ) -> Result<(), String> {
        validate_source_name(name)?;
        if self.has_source(name) && !replace {
            return Err(format!(
                "source `{name}` already exists — pass --force to replace it"
            ));
        }
        let hidden = self.local_ids_under(name);
        if !hidden.is_empty() && !self.has_source(name) {
            return Err(format!(
                "local project(s) {} already use ids starting with `{name}/` — choose another source name",
                hidden.join(", ")
            ));
        }
        let path = Self::file(&self.root);
        let doc = self.doc.get_or_insert_with(Default::default);
        if doc.get("sources").is_none() {
            let mut table = toml_edit::Table::new();
            table.set_implicit(true);
            doc["sources"] = Item::Table(table);
        }
        let sources = doc["sources"].as_table_like_mut().ok_or_else(|| {
            format!(
                "`sources` in {} must hold one `[sources.<name>]` table per source",
                path.display()
            )
        })?;
        if !sources.get(name).is_some_and(Item::is_table_like) {
            sources.insert(name, Item::Table(toml_edit::Table::new()));
        }
        let table = sources
            .get_mut(name)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| format!("could not write source `{name}`"))?;
        validate_source_type(&source.kind)?;
        if let Some(account) = &source.account {
            validate_source_account(account)?;
        }
        set(table, "type", Some(source.kind.as_str().into()));
        set(table, "url", source.url.as_deref().map(Into::into));
        set(table, "account", source.account.as_deref().map(Into::into));
        set(
            table,
            "projects",
            source
                .projects
                .as_ref()
                .map(|ids| ids.iter().collect::<toml_edit::Array>().into()),
        );
        set(
            table,
            "exclude",
            (!source.exclude.is_empty())
                .then(|| source.exclude.iter().collect::<toml_edit::Array>().into()),
        );
        set(
            table,
            "token_env",
            source.token_env.as_deref().map(Into::into),
        );
        set(table, "token", None);
        (self.sources, self.sources_error) = parse_sources(doc, &path);
        self.source(name).map(|_| ())
    }

    pub fn remove_source(&mut self, name: &str) -> bool {
        if !self.has_source(name) {
            return false;
        }
        if self
            .default
            .as_deref()
            .and_then(|id| self.split_source_id(id))
            .is_some_and(|(source, _)| source == name)
        {
            self.default = self.projects.first().map(|p| p.id.clone());
        }
        self.sources.retain(|source| source.name != name);
        if let Some(sources) = self
            .doc
            .as_mut()
            .and_then(|doc| doc.get_mut("sources"))
            .and_then(Item::as_table_like_mut)
        {
            sources.remove(name);
        }
        true
    }
}

fn subtable<'a>(parent: &'a mut dyn TableLike, key: &str) -> Result<&'a mut dyn TableLike, String> {
    if parent.get(key).is_none() {
        let mut table = toml_edit::Table::new();
        table.set_implicit(true);
        parent.insert(key, Item::Table(table));
    }
    parent
        .get_mut(key)
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| format!("`{key}` must be a table"))
}
