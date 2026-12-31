use crate::adapter::{
    AccountBinding, AdapterDescriptor, AdapterRegistry, ProjectAccess, SourceBinding,
    SourceDiscovery, resolve_account_binding,
};
use crate::credentials::{self, Token};
use crate::discover::{
    ask_discovery, connect_configured_with_adapters, connect_with_adapters,
    recover_empty_capabilities_for_binding, save_discovery,
};
use crate::{CreatedProject, ListedProject, SourceError, known_sources_with_adapters};
use cadet_core::{Capability, SourceCapabilities};
use cadet_registry::{Registry, SourceConfig};
use cadet_store_sqlite::SqliteIndex;
use std::fs::File;
use std::time::Duration;

pub struct CheckedSource {
    name: String,
    config: SourceConfig,
    replace: bool,
    new_token: Option<String>,
    discovery: SourceDiscovery,
    pub projects: Vec<String>,
}

impl CheckedSource {
    pub fn discovery(&self) -> &SourceDiscovery {
        &self.discovery
    }

    pub fn server_version(&self) -> Option<&str> {
        self.discovery.server_version.as_deref()
    }

    pub fn listed_projects(&self) -> Vec<ListedProject> {
        self.discovery
            .projects
            .iter()
            .filter(|p| p.access == ProjectAccess::Listed)
            .map(|p| ListedProject {
                id: p.id.clone(),
                storage: p.storage,
            })
            .collect()
    }
}

// Asks the source and changes nothing. Pass the result to `save_source` to keep it.
pub fn check_source(
    reg: &Registry,
    name: &str,
    config: SourceConfig,
    new_token: Option<String>,
    replace: bool,
    warn: &dyn Fn(&str),
) -> Result<CheckedSource, SourceError> {
    check_source_with_adapters(
        reg,
        name,
        config,
        new_token,
        replace,
        &AdapterRegistry::default(),
        warn,
    )
}

pub fn check_source_with_adapters(
    reg: &Registry,
    name: &str,
    config: SourceConfig,
    new_token: Option<String>,
    replace: bool,
    adapters: &AdapterRegistry,
    warn: &dyn Fn(&str),
) -> Result<CheckedSource, SourceError> {
    let mut preview = reg.clone();
    preview
        .put_source(name, &config, replace)
        .map_err(SourceError::Config)?;
    let config = preview.source(name).map_err(SourceError::Config)?.clone();
    let _adapter = adapters.resolve(name, &config)?;
    if new_token.is_some() && config.token_env.is_some() {
        return Err(SourceError::Config(format!(
            "source `{name}` reads its token from `token_env` — give either a token or a variable"
        )));
    }
    let token = match &new_token {
        Some(token) => Token::given(token).map_err(SourceError::Config)?,
        None => credentials::resolve_source_token_for_binding(
            &reg.root,
            name,
            &config.kind,
            config.endpoint(),
            config.account.as_deref(),
            config.token_env.as_deref(),
        )?,
    };
    let expected_account = token.bound_account.clone();
    let conn = connect_with_adapters(reg, name, &config, token, adapters, warn)?;
    let discovery = ask_discovery(
        name,
        &config,
        adapters,
        conn.as_ref(),
        None,
        expected_account.as_deref(),
    )?;
    let projects = discovery
        .projects
        .iter()
        .filter(|p| p.access == ProjectAccess::Listed)
        .map(|p| p.id.clone())
        .collect();
    Ok(CheckedSource {
        name: name.to_string(),
        config,
        replace,
        new_token,
        discovery,
        projects,
    })
}

pub fn save_source(
    reg: &mut Registry,
    checked: &CheckedSource,
    now_ms: i64,
) -> Result<(), SourceError> {
    let CheckedSource {
        name,
        config,
        replace,
        new_token,
        discovery,
        ..
    } = checked;
    let bound_account = discovery.account.as_deref().or(config.account.as_deref());
    let mut persisted_config = config.clone();
    if persisted_config.account.is_none() {
        persisted_config.account = bound_account.map(str::to_string);
    }
    reg.update(|reg| {
        reg.put_source(name, &persisted_config, *replace)?;
        crate::outbox::clear_source_active_targets(&reg.root, name)
            .map_err(|err| err.to_string())?;
        match new_token {
            Some(token) => credentials::save_source_token_for_binding(
                &reg.root,
                name,
                &persisted_config.kind,
                persisted_config.endpoint(),
                bound_account,
                token,
            ),
            None => credentials::sync_source_token_binding(
                &reg.root,
                name,
                &persisted_config.kind,
                persisted_config.endpoint(),
                config.account.as_deref(),
                bound_account,
                persisted_config.token_env.as_deref(),
            ),
        }
    })
    .map_err(SourceError::Config)?;
    save_discovery(reg, name, discovery, now_ms)
}

pub fn replace_source_token(
    reg: &mut Registry,
    name: &str,
    token: String,
    now_ms: i64,
    warn: &dyn Fn(&str),
) -> Result<(), SourceError> {
    replace_source_token_with_adapters(reg, name, token, now_ms, &AdapterRegistry::default(), warn)
}

pub fn replace_source_token_with_adapters(
    reg: &mut Registry,
    name: &str,
    token: String,
    now_ms: i64,
    adapters: &AdapterRegistry,
    warn: &dyn Fn(&str),
) -> Result<(), SourceError> {
    let seen = reg.source(name).map_err(SourceError::Config)?.clone();
    let _adapter = adapters.resolve(name, &seen)?;
    let given = Token::given(&token).map_err(SourceError::Config)?;
    let current = Registry::load_from(reg.root.clone())
        .map_err(|err| SourceError::Config(err.to_string()))?;
    check_unchanged(&current, name, &seen).map_err(SourceError::Config)?;
    let expected_account = reg
        .open_index_if_present()
        .map_err(SourceError::Failed)?
        .map(|idx| idx.listing_account_for_source(name, &seen.kind, seen.endpoint()))
        .transpose()?
        .flatten();
    let conn = connect_with_adapters(reg, name, &seen, given, adapters, warn)?;
    let discovery = ask_discovery(
        name,
        &seen,
        adapters,
        conn.as_ref(),
        None,
        expected_account.as_deref(),
    )?;
    let bound_account = discovery.account.as_deref().or(seen.account.as_deref());
    let mut persisted_config = seen.clone();
    if persisted_config.account.is_none() {
        persisted_config.account = bound_account.map(str::to_string);
    }
    reg.update(|reg| {
        check_unchanged(reg, name, &seen)?;
        if persisted_config.account != seen.account {
            reg.put_source(name, &persisted_config, true)?;
        }
        crate::outbox::clear_source_active_targets(&reg.root, name)
            .map_err(|err| err.to_string())?;
        credentials::save_source_token_for_binding(
            &reg.root,
            name,
            &persisted_config.kind,
            persisted_config.endpoint(),
            bound_account,
            &token,
        )
    })
    .map_err(SourceError::Config)?;
    save_discovery(reg, name, &discovery, now_ms)
}

// A token is typed for the address, provider, and account that were on record when asked for.
fn check_unchanged(reg: &Registry, name: &str, seen: &SourceConfig) -> Result<(), String> {
    let now = reg.source(name)?;
    if now.kind != seen.kind {
        return Err(format!(
            "source `{name}` changed type from `{}` to `{}` in the meantime — run this again",
            seen.kind, now.kind
        ));
    }
    if now.url != seen.url {
        return Err(format!(
            "source `{name}` moved from {} to {} in the meantime — run this again to give a token for the new address",
            seen.endpoint(),
            now.endpoint()
        ));
    }
    if now.account != seen.account {
        return Err(format!(
            "source `{name}` changed `account` in the meantime — run this again"
        ));
    }
    if now.token_env != seen.token_env {
        return Err(format!(
            "`token_env` of source `{name}` changed in the meantime — run this again"
        ));
    }
    Ok(())
}

fn lock_ids(
    reg: &Registry,
    ids: &[String],
    on_wait: impl Fn(&str, Duration),
) -> Result<Vec<File>, SourceError> {
    ids.iter()
        .map(|id| {
            cadet_registry::lock_project(&reg.root, id, |limit| on_wait(id, limit))
                .map_err(|err| SourceError::Failed(err.to_string()))
        })
        .collect()
}

fn existing_index(reg: &Registry) -> Result<Option<SqliteIndex>, SourceError> {
    let path = reg.index_path();
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(SqliteIndex::open(&path)?))
}

fn source_binding_key(index: &SqliteIndex, name: &str, config: &SourceConfig) -> Option<String> {
    let saved_account = index
        .listing_account_for_source(name, &config.kind, config.endpoint())
        .ok()
        .flatten();
    let account = match saved_account.or_else(|| config.account.clone()) {
        Some(raw) => AccountBinding::parse_explicit(&raw).ok()?,
        None => AccountBinding::LegacyEndpoint,
    };
    Some(
        SourceBinding {
            source: name.to_string(),
            provider: config.kind.clone(),
            endpoint: config.endpoint().to_string(),
            account,
        }
        .key(),
    )
}

fn binding_key_is_shared_with_other_source(
    reg: &Registry,
    index: &SqliteIndex,
    exclude_source: &str,
    binding_key: &str,
) -> bool {
    reg.sources.iter().any(|other| {
        other.name != exclude_source
            && other
                .config
                .as_ref()
                .ok()
                .and_then(|cfg| source_binding_key(index, &other.name, cfg))
                .as_deref()
                == Some(binding_key)
    })
}

pub fn remove_source(
    reg: &mut Registry,
    name: &str,
    on_wait: impl Fn(&str, Duration),
) -> Result<(), SourceError> {
    if !reg.has_source(name) {
        return Err(SourceError::Config(
            reg.source(name).err().unwrap_or_default(),
        ));
    }
    let config = reg.source(name).ok().cloned();
    let index = existing_index(reg)?;
    let ids: Vec<String> = match &index {
        Some(index) => index
            .source_project_ids(name)?
            .into_iter()
            .filter(|id| reg.find(id).is_none())
            .collect(),
        None => Vec::new(),
    };
    let _locks = lock_ids(reg, &ids, on_wait)?;
    // A queue that cannot be opened has to fail before the task keys are deleted.
    crate::outbox::clear_source_active_targets(&reg.root, name)
        .map_err(|err| SourceError::Failed(err.to_string()))?;
    // The config entry goes last: while it is there, a removal that failed can be run again.
    if let Some(index) = &index {
        let binding_key = config
            .as_ref()
            .and_then(|cfg| source_binding_key(index, name, cfg));
        for id in &ids {
            index.purge_project(id)?;
        }
        if let Some(binding_key) = binding_key
            && !binding_key_is_shared_with_other_source(reg, index, name, &binding_key)
        {
            index.forget_source_task_keys(&binding_key)?;
        }
        index.forget_listing(name)?;
    }
    reg.update(|reg| {
        crate::outbox::clear_source_active_targets(&reg.root, name)
            .map_err(|err| err.to_string())?;
        reg.remove_source(name);
        credentials::remove_source_token(&reg.root, name)
    })
    .map_err(SourceError::Config)?;
    // A refresh could store something until config.toml changed; the source is gone even if this fails.
    if let Some(index) = index {
        let _ = reg.with_current(|current| {
            if current.has_source(name) {
                return Ok(());
            }
            purge_source_rows(current, &index, name).map_err(|err| err.to_string())
        });
    }
    Ok(())
}

fn purge_source_rows(reg: &Registry, index: &SqliteIndex, name: &str) -> Result<(), SourceError> {
    for id in index.source_project_ids(name)? {
        if reg.find(&id).is_none() {
            index.purge_project(&id)?;
        }
    }
    index.forget_listing(name)?;
    Ok(())
}

pub fn create_source_project(
    reg: &Registry,
    source: &str,
    project_id: &str,
    config_toml: &str,
    force: bool,
    warn: &dyn Fn(&str),
) -> Result<CreatedProject, SourceError> {
    create_source_project_with_adapters(
        reg,
        source,
        project_id,
        config_toml,
        force,
        &AdapterRegistry::default(),
        warn,
    )
}

pub fn create_source_project_with_adapters(
    reg: &Registry,
    source: &str,
    project_id: &str,
    config_toml: &str,
    force: bool,
    adapters: &AdapterRegistry,
    warn: &dyn Fn(&str),
) -> Result<CreatedProject, SourceError> {
    let config = reg.source(source).map_err(SourceError::Config)?;
    let adapter = adapters.resolve_configured(source, config)?;
    let descriptor = adapter.descriptor();
    let load_caps = |reg: &Registry, config: &SourceConfig, descriptor: &AdapterDescriptor| {
        let mut caps = descriptor.capabilities;
        let saved_listing = match reg.open_index_if_present() {
            Ok(Some(idx)) => match idx.listing_for_binding(
                source,
                &config.kind,
                config.endpoint(),
                config.account.as_deref(),
            ) {
                Ok(saved) => saved,
                Err(_) => {
                    caps = SourceCapabilities::read_only();
                    None
                }
            },
            Ok(None) => None,
            Err(_) => {
                caps = SourceCapabilities::read_only();
                None
            }
        };
        if let Some(saved) = &saved_listing {
            caps = caps.intersect(&saved.capabilities);
        } else if descriptor.requires_explicit_account && config.account.is_none() {
            caps = SourceCapabilities::read_only();
        }
        (caps, saved_listing)
    };
    let (mut caps, mut saved_listing) = load_caps(reg, config, &descriptor);
    if !caps.supports(Capability::Create)
        && recover_empty_capabilities_for_binding(
            reg,
            source,
            None,
            Some(Capability::Create),
            adapters,
            warn,
        )?
    {
        (caps, saved_listing) = load_caps(reg, config, &descriptor);
    }
    if !caps.supports(Capability::Create) {
        return Err(SourceError::Unsupported(format!(
            "source `{source}` does not support creating projects"
        )));
    }
    let expected_account = saved_listing
        .as_ref()
        .and_then(|saved| saved.account_id.as_deref());
    let (conn, bound_account) =
        connect_configured_with_adapters(reg, source, expected_account, adapters, warn)?;
    let live_account = conn.account_id()?;
    let effective_expected = expected_account.or(bound_account.as_deref());
    resolve_account_binding(
        source,
        &descriptor,
        config,
        effective_expected,
        live_account.as_deref(),
    )?;
    if !caps
        .intersect(&conn.capabilities())
        .supports(Capability::Create)
    {
        return Err(SourceError::Unsupported(format!(
            "source `{source}` does not support creating projects"
        )));
    }
    conn.create_project(project_id, config_toml, force)
}

pub fn forget_project(
    reg: &mut Registry,
    id: &str,
    on_wait: impl Fn(&str, Duration),
) -> Result<(), SourceError> {
    forget_project_with_adapters(reg, id, &AdapterRegistry::default(), on_wait)
}

pub fn forget_project_with_adapters(
    reg: &mut Registry,
    id: &str,
    adapters: &AdapterRegistry,
    on_wait: impl Fn(&str, Duration),
) -> Result<(), SourceError> {
    let (source, project) = reg
        .split_source_id(id)
        .ok_or_else(|| SourceError::Config(format!("`{id}` names no project of a source")))?;
    let known = known_sources_with_adapters(reg, adapters)?
        .into_iter()
        .filter(|known| known.name == source)
        .flat_map(|known| known.projects)
        .find(|known| known.project.id == id)
        .ok_or_else(|| {
            SourceError::NotServed(format!(
                "no project `{id}` is known — see `cadet source ls`"
            ))
        })?;
    if known.listed {
        return Err(SourceError::Config(format!(
            "source `{source}` serves `{project}` — if it was removed on the server, run `cadet source ls` first; otherwise limit the source with `projects` or `exclude` in config.toml, or remove it with `cadet source rm {source}`"
        )));
    }
    let _locks = lock_ids(reg, &[id.to_string()], on_wait)?;
    let index = SqliteIndex::open(&reg.index_path())?;
    let binding_key = reg
        .source(source)
        .ok()
        .and_then(|cfg| source_binding_key(&index, source, cfg));
    index.purge_project(id)?;
    if let Some(binding_key) = binding_key
        && !binding_key_is_shared_with_other_source(reg, &index, source, &binding_key)
    {
        index.forget_source_project_task_keys(&binding_key, project)?;
    }
    index.forget_listed(source, project)?;
    reg.with_current(|current| {
        crate::outbox::clear_source_project_active_target(&current.root, source, project)
            .map_err(|err| err.to_string())
    })
    .map_err(SourceError::Failed)?;
    if reg.default.as_deref() == Some(id) {
        reg.update(|reg| {
            if reg.default.as_deref() == Some(id) {
                reg.default = reg.projects.first().map(|p| p.id.clone());
            }
            Ok(())
        })
        .map_err(SourceError::Config)?;
    }
    Ok(())
}
