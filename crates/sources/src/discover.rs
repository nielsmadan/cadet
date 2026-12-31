use crate::adapter::{
    AdapterRegistry, ConnectContext, ListingCompleteness, ProjectAccess, SourceConnection,
    SourceDiscovery, resolve_account_binding,
};
use crate::{SourceError, credentials};
use cadet_backend_remote::{StorageKind, normalize_server_version};
use cadet_core::{Capability, SourceCapabilities};
use cadet_registry::{Project, Registry, SourceConfig};
use cadet_store_sqlite::{
    DiscoveredProjectRecord, DiscoveryRecord, SavedProjectStatus, SqliteIndex,
};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct KnownProject {
    pub project: Project,
    // False once the source has answered without it, lost access, or deleted it.
    pub listed: bool,
    pub access: ProjectAccess,
    pub display_name: Option<String>,
    pub capabilities: SourceCapabilities,
    pub synced_ms: Option<i64>,
    pub storage: Option<StorageKind>,
}

#[derive(Debug, Clone)]
pub struct KnownSource {
    pub name: String,
    pub config: Result<SourceConfig, String>,
    pub provider_label: Option<String>,
    pub account_id: Option<String>,
    pub completeness: ListingCompleteness,
    pub capabilities: SourceCapabilities,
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
    known_source_projects_with_index_and_adapters(reg, index, &AdapterRegistry::default())
}

pub fn known_source_projects_with_index_and_adapters(
    reg: &Registry,
    index: Option<&SqliteIndex>,
    adapters: &AdapterRegistry,
) -> Result<(Vec<Project>, Vec<String>), SourceError> {
    read_source_projects(reg, index, false, adapters)
}

fn read_source_projects(
    reg: &Registry,
    index: Option<&SqliteIndex>,
    allow_unreadable: bool,
    adapters: &AdapterRegistry,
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
        if adapters.resolve_configured(&source.name, config).is_err() {
            unreadable.push(format!("source `{}`", source.name));
            continue;
        }
        let Some(index) = index else {
            continue;
        };
        let saved = match index.listing_for_binding(
            &source.name,
            &config.kind,
            config.endpoint(),
            config.account.as_deref(),
        ) {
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
    source_prefixes_with_adapters(reg, &AdapterRegistry::default())
}

pub fn source_prefixes_with_adapters(
    reg: &Registry,
    adapters: &AdapterRegistry,
) -> Result<SourcePrefixes, SourceError> {
    if reg.sources.is_empty() && reg.sources_error.is_none() {
        return Ok(SourcePrefixes::default());
    }
    let index = reg.open_index_if_present().map_err(SourceError::Failed)?;
    let (projects, unreadable) = read_source_projects(reg, index.as_ref(), true, adapters)?;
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
    prefix_warnings_with_adapters(reg, &AdapterRegistry::default())
}

pub fn prefix_warnings_with_adapters(
    reg: &Registry,
    adapters: &AdapterRegistry,
) -> Result<Vec<String>, SourceError> {
    let mut groups = BTreeMap::<String, (String, Vec<String>)>::new();
    let prefixes = source_prefixes_with_adapters(reg, adapters)?;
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
    known_sources_with_adapters(reg, &AdapterRegistry::default())
}

pub fn known_sources_with_adapters(
    reg: &Registry,
    adapters: &AdapterRegistry,
) -> Result<Vec<KnownSource>, SourceError> {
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
                provider_label: None,
                account_id: None,
                completeness: ListingCompleteness::Complete,
                capabilities: SourceCapabilities::read_only(),
                synced_ms: None,
                server_version: None,
                projects: Vec::new(),
                hidden: Vec::new(),
                unmatched_excludes: Vec::new(),
            };
            let Ok(config) = &source.config else {
                return Ok(known);
            };
            let adapter = match adapters.resolve_configured(&source.name, config) {
                Ok(adapter) => adapter,
                Err(err) => {
                    known.config = Err(err.to_string());
                    return Ok(known);
                }
            };
            let descriptor = adapter.descriptor();
            known.provider_label = Some(descriptor.label);
            known.capabilities = descriptor.capabilities;
            known.account_id = config.account.clone();
            let Some(saved) = index.listing_for_binding(
                &source.name,
                &config.kind,
                config.endpoint(),
                config.account.as_deref(),
            )?
            else {
                return Ok(known);
            };
            known.synced_ms = Some(saved.synced_ms);
            known.server_version = saved
                .server_version
                .as_deref()
                .and_then(normalize_server_version);
            known.completeness = saved.completeness.into();
            known.capabilities = descriptor.capabilities.intersect(&saved.capabilities);
            if saved.account_id.is_some() {
                known.account_id = saved.account_id;
            }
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
                let access = ProjectAccess::from(saved.status);
                let capabilities =
                    if !matches!(access, ProjectAccess::LostAccess | ProjectAccess::Deleted) {
                        known.capabilities.intersect(&saved.capabilities)
                    } else {
                        SourceCapabilities::read_only()
                    };
                known.projects.push(KnownProject {
                    synced_ms: index.last_sync(&project.id)?,
                    project,
                    listed: saved.listed && access.is_listed(),
                    access,
                    display_name: saved.display_name.clone(),
                    capabilities,
                    storage: saved.storage.as_deref().map(StorageKind::parse),
                });
            }
            Ok(known)
        })
        .collect()
}

pub(crate) fn connect_with_adapters(
    reg: &Registry,
    name: &str,
    config: &SourceConfig,
    token: credentials::Token,
    adapters: &AdapterRegistry,
    warn: &dyn Fn(&str),
) -> Result<Arc<dyn SourceConnection>, SourceError> {
    let adapter = adapters.resolve(name, config)?;
    adapter.connect(
        ConnectContext {
            registry: reg,
            source_name: name,
            config,
            token,
        },
        warn,
    )
}

pub(crate) fn connect_configured_with_adapters(
    reg: &Registry,
    name: &str,
    expected_account: Option<&str>,
    adapters: &AdapterRegistry,
    warn: &dyn Fn(&str),
) -> Result<(Arc<dyn SourceConnection>, Option<String>), SourceError> {
    let config = reg.source(name).map_err(SourceError::Config)?;
    let _adapter = adapters.resolve_configured(name, config)?;
    let token = credentials::resolve_source_token_for_binding(
        &reg.root,
        name,
        &config.kind,
        config.endpoint(),
        config.account.as_deref().or(expected_account),
        config.token_env.as_deref(),
    )?;
    let bound_account = token.bound_account.clone();
    let conn = connect_with_adapters(reg, name, config, token, adapters, warn)?;
    Ok((conn, bound_account))
}

pub(crate) fn ask_discovery(
    name: &str,
    config: &SourceConfig,
    adapters: &AdapterRegistry,
    conn: &dyn SourceConnection,
    checkpoint: Option<&[u8]>,
    expected_cached_account: Option<&str>,
) -> Result<SourceDiscovery, SourceError> {
    let adapter = adapters.resolve(name, config)?;
    let descriptor = adapter.descriptor();
    let mut discovery = conn.discover(checkpoint)?;
    let live_account = discovery.account.as_deref();
    let binding = resolve_account_binding(
        name,
        &descriptor,
        config,
        expected_cached_account,
        live_account,
    )?;
    discovery.account = binding.as_id().map(str::to_string);
    discovery.server_version = discovery
        .server_version
        .as_deref()
        .and_then(normalize_server_version);
    discovery.capabilities = descriptor
        .capabilities
        .intersect(&conn.capabilities())
        .intersect(&discovery.capabilities);
    for project in &mut discovery.projects {
        project.capabilities = if !matches!(
            project.access,
            ProjectAccess::LostAccess | ProjectAccess::Deleted
        ) {
            discovery.capabilities.intersect(&project.capabilities)
        } else {
            SourceCapabilities::read_only()
        };
    }
    Ok(discovery)
}

pub(crate) fn save_discovery(
    reg: &Registry,
    name: &str,
    discovery: &SourceDiscovery,
    now_ms: i64,
) -> Result<(), SourceError> {
    if discovery.is_stored {
        return Ok(());
    }
    let config = reg.source(name).map_err(SourceError::Config)?;
    let server_version = discovery
        .server_version
        .as_deref()
        .and_then(normalize_server_version);
    let records: Vec<DiscoveredProjectRecord> = discovery
        .projects
        .iter()
        .map(|project| DiscoveredProjectRecord {
            id: project.id.clone(),
            storage: project.storage.map(|kind| kind.as_str().to_string()),
            status: SavedProjectStatus::from(project.access),
            provider_id: Some(project.provider_id.clone()),
            display_name: project.display_name.clone(),
            capabilities: if !matches!(
                project.access,
                ProjectAccess::LostAccess | ProjectAccess::Deleted
            ) {
                discovery.capabilities.intersect(&project.capabilities)
            } else {
                SourceCapabilities::read_only()
            },
        })
        .collect();
    let index = SqliteIndex::open(&reg.index_path())?;
    index.record_discovery(DiscoveryRecord {
        source: name,
        provider: &config.kind,
        url: config.endpoint(),
        account_id: discovery.account.as_deref(),
        server_version: server_version.as_deref(),
        capabilities: discovery.capabilities,
        completeness: (&discovery.completeness).into(),
        checkpoint: discovery.checkpoint.as_deref(),
        projects: &records,
        now_ms,
    })?;
    Ok(())
}

pub(crate) fn saved_listing_state(
    reg: &Registry,
    name: &str,
    config: &SourceConfig,
) -> (Option<Vec<u8>>, Option<String>) {
    let Some(index) = reg.open_index_if_present().ok().flatten() else {
        return (None, None);
    };
    let Some(saved) = index
        .listing_for_binding(
            name,
            &config.kind,
            config.endpoint(),
            config.account.as_deref(),
        )
        .ok()
        .flatten()
    else {
        return (None, None);
    };
    (saved.checkpoint, saved.account_id)
}

pub(crate) fn recover_empty_capabilities_for_binding(
    reg: &Registry,
    source_name: &str,
    project: Option<&str>,
    required: Option<Capability>,
    adapters: &AdapterRegistry,
    warn: &dyn Fn(&str),
) -> Result<bool, SourceError> {
    let config = reg.source(source_name).map_err(SourceError::Config)?;
    let descriptor = adapters
        .resolve_configured(source_name, config)?
        .descriptor();
    let descriptor_allows = match required {
        Some(cap) => descriptor.capabilities.supports(cap),
        None => descriptor.capabilities.any_write(),
    };
    if !descriptor_allows {
        return Ok(false);
    }
    let Some(index) = reg.open_index_if_present().map_err(SourceError::Failed)? else {
        return Ok(false);
    };
    if !index.has_empty_capabilities_for_binding(
        source_name,
        &config.kind,
        config.endpoint(),
        config.account.as_deref(),
        project,
    )? {
        return Ok(false);
    }
    refresh_source_with_adapters(
        reg,
        source_name,
        jiff::Timestamp::now().as_millisecond(),
        adapters,
        warn,
    )?;
    Ok(true)
}

pub fn refresh_source(
    reg: &Registry,
    name: &str,
    now_ms: i64,
    warn: &dyn Fn(&str),
) -> Result<(), SourceError> {
    refresh_source_with_adapters(reg, name, now_ms, &AdapterRegistry::default(), warn)
}

pub fn refresh_source_with_adapters(
    reg: &Registry,
    name: &str,
    now_ms: i64,
    adapters: &AdapterRegistry,
    warn: &dyn Fn(&str),
) -> Result<(), SourceError> {
    let config = reg.source(name).map_err(SourceError::Config)?;
    let (checkpoint, expected_account) = saved_listing_state(reg, name, config);
    let (conn, bound_account) =
        connect_configured_with_adapters(reg, name, expected_account.as_deref(), adapters, warn)?;
    let effective_expected = expected_account.or(bound_account);
    let discovery = ask_discovery(
        name,
        config,
        adapters,
        conn.as_ref(),
        checkpoint.as_deref(),
        effective_expected.as_deref(),
    )?;
    save_discovery(reg, name, &discovery, now_ms)
}

// Asks every source at once, so several that do not answer cost no more than one.
pub fn refresh_sources(
    reg: &Registry,
    now_ms: i64,
    warn: &dyn Fn(&str),
) -> Vec<(String, Result<(), SourceError>)> {
    refresh_sources_with_adapters(reg, now_ms, &AdapterRegistry::default(), warn)
}

pub fn refresh_sources_with_adapters(
    reg: &Registry,
    now_ms: i64,
    adapters: &AdapterRegistry,
    warn: &dyn Fn(&str),
) -> Vec<(String, Result<(), SourceError>)> {
    let prepared: Vec<_> = reg
        .sources
        .iter()
        .map(|source| {
            let name = source.name.as_str();
            let config = reg.source(name).ok().cloned();
            let (checkpoint, expected_account) = config
                .as_ref()
                .map(|cfg| saved_listing_state(reg, name, cfg))
                .unwrap_or((None, None));
            let conn = connect_configured_with_adapters(
                reg,
                name,
                expected_account.as_deref(),
                adapters,
                warn,
            );
            (name, config, checkpoint, expected_account, conn)
        })
        .collect();
    let answers: Vec<_> = std::thread::scope(|scope| {
        let asked: Vec<_> = prepared
            .into_iter()
            .map(|(name, config, checkpoint, expected_account, conn)| {
                let adapters = adapters.clone();
                (
                    name,
                    scope.spawn(move || {
                        let (conn, bound_account) = conn?;
                        let config = config.ok_or_else(|| {
                            SourceError::Config(format!("unknown source `{name}`"))
                        })?;
                        let effective_expected = expected_account.or(bound_account);
                        ask_discovery(
                            name,
                            &config,
                            &adapters,
                            conn.as_ref(),
                            checkpoint.as_deref(),
                            effective_expected.as_deref(),
                        )
                    }),
                )
            })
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
            let saved = answer.and_then(|discovery| save_discovery(reg, name, &discovery, now_ms));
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
    find_project_with_adapters(reg, id, now_ms, &AdapterRegistry::default(), warn)
}

pub fn find_project_with_adapters(
    reg: &Registry,
    id: &str,
    now_ms: i64,
    adapters: &AdapterRegistry,
    warn: &dyn Fn(&str),
) -> Result<Option<Project>, SourceError> {
    if let Some(project) = reg.find(id) {
        return Ok(Some(project.clone()));
    }
    let Some((source, wanted)) = reg.split_source_id(id) else {
        return Ok(None);
    };
    let config = reg.source(source).map_err(SourceError::Config)?;
    let _adapter = adapters.resolve_configured(source, config)?;
    let project = reg
        .source_project(source, wanted)
        .map_err(SourceError::Config)?;
    let saved = SqliteIndex::open(&reg.index_path())?.listing_for_binding(
        source,
        &config.kind,
        config.endpoint(),
        config.account.as_deref(),
    )?;
    if saved.is_some_and(|saved| saved.projects.iter().any(|p| p.id == wanted)) {
        return Ok(Some(project));
    }
    let (checkpoint, expected_account) = saved_listing_state(reg, source, config);
    let (conn, bound_account) =
        connect_configured_with_adapters(reg, source, expected_account.as_deref(), adapters, warn)?;
    let effective_expected = expected_account.or(bound_account);
    let discovery = ask_discovery(
        source,
        config,
        adapters,
        conn.as_ref(),
        checkpoint.as_deref(),
        effective_expected.as_deref(),
    )?;
    save_discovery(reg, source, &discovery, now_ms)?;
    if let Some(found) = discovery.projects.iter().find(|p| p.id == wanted) {
        return match found.access {
            ProjectAccess::Listed | ProjectAccess::Unlisted => Ok(Some(project)),
            ProjectAccess::LostAccess => Err(SourceError::AccessLost(format!(
                "access to `{wanted}` on source `{source}` was lost"
            ))),
            ProjectAccess::Deleted => Err(SourceError::ProjectDeleted(format!(
                "project `{wanted}` was deleted on source `{source}`"
            ))),
        };
    }
    let filter = config.filter().map_err(SourceError::Config)?;
    let served: Vec<String> = discovery
        .projects
        .iter()
        .filter(|p| p.access.is_listed() && filter.matches(&p.id))
        .map(|p| format!("{source}/{}", p.id))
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
