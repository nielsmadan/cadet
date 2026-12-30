use crate::credentials::{self, Token};
use crate::discover::{ask, connect, connect_configured, save_answer};
use crate::{CreatedProject, ListedProject, ServerListing, SourceError, known_sources};
use cadet_registry::{CadetSource, Registry};
use cadet_store_sqlite::SqliteIndex;
use std::fs::File;
use std::time::Duration;

pub struct CheckedSource {
    name: String,
    config: CadetSource,
    replace: bool,
    new_token: Option<String>,
    listing: ServerListing,
    pub projects: Vec<String>,
}

impl CheckedSource {
    pub fn server_version(&self) -> Option<&str> {
        self.listing.server_version.as_deref()
    }

    pub fn listed_projects(&self) -> &[ListedProject] {
        &self.listing.projects
    }
}

// Asks the source and changes nothing. Pass the result to `save_source` to keep it.
pub fn check_source(
    reg: &Registry,
    name: &str,
    config: CadetSource,
    new_token: Option<String>,
    replace: bool,
    warn: &dyn Fn(&str),
) -> Result<CheckedSource, SourceError> {
    let mut preview = reg.clone();
    preview
        .put_source(name, &config, replace)
        .map_err(SourceError::Config)?;
    let config = preview.source(name).map_err(SourceError::Config)?.clone();
    if new_token.is_some() && config.token_env.is_some() {
        return Err(SourceError::Config(format!(
            "source `{name}` reads its token from `token_env` — give either a token or a variable"
        )));
    }
    let token = match &new_token {
        Some(token) => Token::given(token).map_err(SourceError::Config)?,
        None => credentials::resolve_source_token(
            &reg.root,
            name,
            &config.url,
            config.token_env.as_deref(),
        )?,
    };
    let listing = ask(name, &connect(&config, token, warn)?)?;
    let projects = listing.projects.iter().map(|p| p.id.clone()).collect();
    Ok(CheckedSource {
        name: name.to_string(),
        config,
        replace,
        new_token,
        listing,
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
        listing,
        ..
    } = checked;
    reg.update(|reg| {
        reg.put_source(name, config, *replace)?;
        match new_token {
            Some(token) => credentials::save_source_token(&reg.root, name, &config.url, token),
            None => credentials::drop_unused_source_token(
                &reg.root,
                name,
                &config.url,
                config.token_env.as_deref(),
            ),
        }
    })
    .map_err(SourceError::Config)?;
    save_answer(reg, name, listing, now_ms)
}

pub fn replace_source_token(
    reg: &mut Registry,
    name: &str,
    token: String,
    now_ms: i64,
    warn: &dyn Fn(&str),
) -> Result<(), SourceError> {
    let seen = reg.source(name).map_err(SourceError::Config)?.clone();
    let given = Token::given(&token).map_err(SourceError::Config)?;
    let current = Registry::load_from(reg.root.clone())
        .map_err(|err| SourceError::Config(err.to_string()))?;
    check_unchanged(&current, name, &seen).map_err(SourceError::Config)?;
    let listing = ask(name, &connect(&seen, given, warn)?)?;
    reg.update(|reg| {
        check_unchanged(reg, name, &seen)?;
        credentials::save_source_token(&reg.root, name, &seen.url, &token)
    })
    .map_err(SourceError::Config)?;
    save_answer(reg, name, &listing, now_ms)
}

// A token is typed for the address that was on record when it was asked for.
fn check_unchanged(reg: &Registry, name: &str, seen: &CadetSource) -> Result<(), String> {
    let now = reg.source(name)?;
    if now.url != seen.url {
        return Err(format!(
            "source `{name}` moved from {} to {} in the meantime — run this again to give a token for the new address",
            seen.url, now.url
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
    // The config entry goes last: while it is there, a removal that failed can be run again.
    if let Some(index) = index {
        for id in &ids {
            index.purge_project(id)?;
        }
        index.forget_listing(name)?;
    }
    reg.update(|reg| {
        reg.remove_source(name);
        credentials::remove_source_token(&reg.root, name)
    })
    .map_err(SourceError::Config)
}

pub fn create_source_project(
    reg: &Registry,
    source: &str,
    project_id: &str,
    config_toml: &str,
    force: bool,
    warn: &dyn Fn(&str),
) -> Result<CreatedProject, SourceError> {
    let server = connect_configured(reg, source, warn)?;
    server
        .create_project(project_id, config_toml, force)
        .map_err(|err| SourceError::from_backend(source, &err))
}

pub fn forget_project(
    reg: &mut Registry,
    id: &str,
    on_wait: impl Fn(&str, Duration),
) -> Result<(), SourceError> {
    let (source, project) = reg
        .split_source_id(id)
        .ok_or_else(|| SourceError::Config(format!("`{id}` names no project of a source")))?;
    let known = known_sources(reg)?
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
    index.purge_project(id)?;
    index.forget_listed(source, project)?;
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
