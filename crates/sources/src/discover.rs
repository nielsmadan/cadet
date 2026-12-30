use crate::{SourceError, credentials};
use cadet_backend_remote::{RemoteServer, ServerListing, StorageKind, normalize_server_version};
use cadet_registry::{CadetSource, Project, Registry};
use cadet_store_sqlite::SqliteIndex;
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct KnownProject {
    pub project: Project,
    // False once the source has answered without it. It may be unavailable for a while or gone.
    pub listed: bool,
    pub synced_ms: Option<i64>,
    pub storage: Option<StorageKind>,
}

#[derive(Debug, Clone)]
pub struct KnownSource {
    pub name: String,
    pub config: Result<CadetSource, String>,
    pub synced_ms: Option<i64>,
    pub server_version: Option<String>,
    pub projects: Vec<KnownProject>,
    // Ids that a local project of the same id takes precedence over.
    pub hidden: Vec<String>,
    pub unmatched_excludes: Vec<String>,
}

pub fn known_source_projects_with_index(
    reg: &Registry,
    index: Option<&SqliteIndex>,
) -> Result<(Vec<Project>, Vec<String>), SourceError> {
    read_source_projects(reg, index, false)
}

fn read_source_projects(
    reg: &Registry,
    index: Option<&SqliteIndex>,
    allow_unreadable: bool,
) -> Result<(Vec<Project>, Vec<String>), SourceError> {
    let mut projects = Vec::new();
    let mut unreadable = Vec::new();
    if let Some(err) = &reg.sources_error {
        unreadable.push(format!("sources ({err})"));
    }
    if reg.sources.is_empty() {
        return Ok((projects, unreadable));
    }
    for source in &reg.sources {
        let Ok(config) = &source.config else {
            unreadable.push(format!("source `{}`", source.name));
            continue;
        };
        let Some(index) = index else {
            continue;
        };
        let saved = match index.listing(&source.name, &config.url) {
            Ok(Some(saved)) => saved,
            Ok(None) => continue,
            Err(error) if !allow_unreadable => return Err(error.into()),
            Err(error) => {
                unreadable.push(format!("source `{}` ({error})", source.name));
                continue;
            }
        };
        let filter = config.filter().map_err(SourceError::Config)?;
        for saved in saved.projects.iter().filter(|p| filter.matches(&p.id)) {
            let project = match reg.source_project(&source.name, &saved.id) {
                Ok(project) => project,
                Err(error) if !allow_unreadable => return Err(SourceError::Config(error)),
                Err(error) => {
                    unreadable.push(format!("source `{}` ({error})", source.name));
                    continue;
                }
            };
            if reg.find(&project.id).is_some() {
                continue;
            }
            projects.push(project);
        }
    }
    Ok((projects, unreadable))
}

#[derive(Default)]
pub struct SourcePrefixes {
    pub known: BTreeMap<String, String>,
    pub aliases: BTreeMap<String, Vec<String>>,
    pub unchecked: Vec<String>,
    pub diagnostics: Vec<String>,
}

pub fn source_prefixes(reg: &Registry) -> Result<SourcePrefixes, SourceError> {
    if reg.sources.is_empty() && reg.sources_error.is_none() {
        return Ok(SourcePrefixes::default());
    }
    let index = reg.open_index_if_present().map_err(SourceError::Failed)?;
    let (projects, unreadable) = read_source_projects(reg, index.as_ref(), true)?;
    let mut prefixes = SourcePrefixes {
        diagnostics: unreadable
            .iter()
            .map(|name| format!("could not check prefix of {name}"))
            .collect(),
        unchecked: unreadable,
        ..Default::default()
    };
    for project in projects {
        let entry = match reg.client_prefix(&project.id) {
            Some(prefix) => Ok(Some((prefix.to_string(), Vec::new()))),
            None => Registry::project_prefixes_with_index(&project, index.as_ref()),
        };
        match entry {
            Ok(Some((prefix, aliases))) => {
                if !aliases.is_empty() {
                    prefixes.aliases.insert(project.id.clone(), aliases);
                }
                prefixes.known.insert(project.id, prefix);
            }
            Ok(None) => prefixes.unchecked.push(project.id),
            Err(error) => {
                prefixes.unchecked.push(project.id);
                prefixes.diagnostics.push(format!(
                    "cannot read {}: {error}",
                    reg.index_path().display()
                ));
            }
        }
    }
    Ok(prefixes)
}

pub fn prefix_warnings(reg: &Registry) -> Result<Vec<String>, SourceError> {
    let mut groups = BTreeMap::<String, (String, Vec<String>)>::new();
    let prefixes = source_prefixes(reg)?;
    for (id, prefix) in prefixes.known {
        groups
            .entry(prefix.to_ascii_lowercase())
            .or_insert_with(|| (prefix, Vec::new()))
            .1
            .push(id.clone());
        if let Some(aliases) = prefixes.aliases.get(&id) {
            for alias in aliases {
                let entry = groups
                    .entry(alias.to_ascii_lowercase())
                    .or_insert_with(|| (alias.clone(), Vec::new()));
                if !entry.1.contains(&id) {
                    entry.1.push(id.clone());
                }
            }
        }
    }
    let mut warnings = prefixes.diagnostics;
    if groups.is_empty() {
        return Ok(warnings);
    }
    let index = reg.open_index_if_present().map_err(SourceError::Failed)?;
    for project in &reg.projects {
        if let Ok(Some((prefix, aliases))) =
            Registry::project_prefixes_with_index(project, index.as_ref())
        {
            for candidate in std::iter::once(prefix).chain(aliases) {
                if let Some((_, ids)) = groups.get_mut(&candidate.to_ascii_lowercase())
                    && !ids.contains(&project.id)
                {
                    ids.push(project.id.clone());
                }
            }
        }
    }
    warnings.extend(groups.into_values().filter(|(_, ids)| ids.len() > 1).map(|(prefix, ids)| {
        format!("shared prefix `{prefix}` in {} — give one project another prefix with `cadet source rename {} --prefix <prefix>`", ids.join(", "), ids[0])
    }));
    Ok(warnings)
}

// Reads only local state, so it never waits for a source.
pub fn known_sources(reg: &Registry) -> Result<Vec<KnownSource>, SourceError> {
    if reg.sources.is_empty() {
        return Ok(Vec::new());
    }
    let index = SqliteIndex::open(&reg.index_path())?;
    reg.sources
        .iter()
        .map(|source| {
            let mut known = KnownSource {
                name: source.name.clone(),
                config: source.config.clone(),
                synced_ms: None,
                server_version: None,
                projects: Vec::new(),
                hidden: Vec::new(),
                unmatched_excludes: Vec::new(),
            };
            let Ok(config) = &source.config else {
                return Ok(known);
            };
            let Some(saved) = index.listing(&source.name, &config.url)? else {
                return Ok(known);
            };
            known.synced_ms = Some(saved.synced_ms);
            known.server_version = saved
                .server_version
                .as_deref()
                .and_then(normalize_server_version);
            let filter = config.filter().map_err(SourceError::Config)?;
            known.unmatched_excludes = filter
                .exclude
                .iter()
                .filter(|pat| {
                    !saved
                        .projects
                        .iter()
                        .any(|p| p.listed && pat.matches(&p.id))
                })
                .map(|pat| pat.as_str().to_string())
                .collect();
            for saved in saved.projects.iter().filter(|p| filter.matches(&p.id)) {
                let project = reg
                    .source_project(&source.name, &saved.id)
                    .map_err(SourceError::Config)?;
                if reg.find(&project.id).is_some() {
                    known.hidden.push(project.id);
                    continue;
                }
                known.projects.push(KnownProject {
                    synced_ms: index.last_sync(&project.id)?,
                    project,
                    listed: saved.listed,
                    storage: saved.storage.as_deref().map(StorageKind::parse),
                });
            }
            Ok(known)
        })
        .collect()
}

// Warns before anything is sent, so a warning about the connection comes in time.
pub(crate) fn connect(
    config: &CadetSource,
    token: credentials::Token,
    warn: &dyn Fn(&str),
) -> Result<RemoteServer, SourceError> {
    let insecure = credentials::insecure_url_warning(&config.url);
    for warning in token.warnings.iter().chain(&insecure) {
        warn(warning);
    }
    RemoteServer::new(&config.url, token.value).map_err(|err| SourceError::Config(err.to_string()))
}

pub(crate) fn ask(name: &str, server: &RemoteServer) -> Result<ServerListing, SourceError> {
    server
        .list_projects()
        .map_err(|err| SourceError::from_backend(name, &err))
}

pub(crate) fn connect_configured(
    reg: &Registry,
    name: &str,
    warn: &dyn Fn(&str),
) -> Result<RemoteServer, SourceError> {
    let config = reg.source(name).map_err(SourceError::Config)?;
    let token = credentials::resolve_source_token(
        &reg.root,
        name,
        &config.url,
        config.token_env.as_deref(),
    )?;
    connect(config, token, warn)
}

pub(crate) fn save_answer(
    reg: &Registry,
    name: &str,
    listing: &ServerListing,
    now_ms: i64,
) -> Result<(), SourceError> {
    let config = reg.source(name).map_err(SourceError::Config)?;
    let projects: Vec<(&str, Option<&str>)> = listing
        .projects
        .iter()
        .map(|project| {
            (
                project.id.as_str(),
                project.storage.map(StorageKind::as_str),
            )
        })
        .collect();
    SqliteIndex::open(&reg.index_path())?.record_source_listing(
        name,
        &config.url,
        listing.server_version.as_deref(),
        &projects,
        now_ms,
    )?;
    Ok(())
}

pub fn refresh_source(
    reg: &Registry,
    name: &str,
    now_ms: i64,
    warn: &dyn Fn(&str),
) -> Result<(), SourceError> {
    let listing = ask(name, &connect_configured(reg, name, warn)?)?;
    save_answer(reg, name, &listing, now_ms)
}

// Asks every source at once, so several that do not answer cost no more than one.
pub fn refresh_sources(
    reg: &Registry,
    now_ms: i64,
    warn: &dyn Fn(&str),
) -> Vec<(String, Result<(), SourceError>)> {
    let servers: Vec<_> = reg
        .sources
        .iter()
        .map(|source| {
            let name = source.name.as_str();
            (name, connect_configured(reg, name, warn))
        })
        .collect();
    let answers: Vec<_> = std::thread::scope(|scope| {
        let asked: Vec<_> = servers
            .into_iter()
            .map(|(name, server)| (name, scope.spawn(move || ask(name, &server?))))
            .collect();
        asked
            .into_iter()
            .map(|(name, asked)| {
                let answer = asked.join().unwrap_or_else(|_| {
                    Err(SourceError::Failed(format!(
                        "source `{name}`: asking it failed unexpectedly"
                    )))
                });
                (name, answer)
            })
            .collect()
    });
    answers
        .into_iter()
        .map(|(name, answer)| {
            let saved = answer.and_then(|listing| save_answer(reg, name, &listing, now_ms));
            (name.to_string(), saved)
        })
        .collect()
}

// Asks the source only for a project it has not listed before.
pub fn find_project(
    reg: &Registry,
    id: &str,
    now_ms: i64,
    warn: &dyn Fn(&str),
) -> Result<Option<Project>, SourceError> {
    if let Some(project) = reg.find(id) {
        return Ok(Some(project.clone()));
    }
    let Some((source, wanted)) = reg.split_source_id(id) else {
        return Ok(None);
    };
    let project = reg
        .source_project(source, wanted)
        .map_err(SourceError::Config)?;
    let config = reg.source(source).map_err(SourceError::Config)?;
    let saved = SqliteIndex::open(&reg.index_path())?.listing(source, &config.url)?;
    if saved.is_some_and(|saved| saved.projects.iter().any(|p| p.id == wanted)) {
        return Ok(Some(project));
    }
    let listing = ask(source, &connect_configured(reg, source, warn)?)?;
    save_answer(reg, source, &listing, now_ms)?;
    if listing.projects.iter().any(|served| served.id == wanted) {
        return Ok(Some(project));
    }
    let filter = config.filter().map_err(SourceError::Config)?;
    let served: Vec<String> = listing
        .projects
        .iter()
        .filter(|served| filter.matches(&served.id))
        .map(|served| format!("{source}/{}", served.id))
        .collect();
    Err(SourceError::NotServed(format!(
        "source `{source}` serves no project `{wanted}` — it serves: {}",
        if served.is_empty() {
            "(none)".to_string()
        } else {
            served.join(", ")
        }
    )))
}
