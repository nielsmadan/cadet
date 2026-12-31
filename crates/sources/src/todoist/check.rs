use super::TODOIST_SOURCE;
use super::api::Client;
use crate::{
    AdapterRegistry, SourceError, check_source_with_adapters, credentials,
    known_sources_with_adapters, open_project_with_adapters, refresh_source_with_adapters,
    save_source,
};
use cadet_registry::{Registry, SourceConfig};
use std::path::Path;

const SOURCE: &str = "check";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub projects: usize,
    pub active: usize,
    pub sub_tasks: usize,
    pub recurring: usize,
    // How the service answers a checkpoint it never gave out.
    pub unknown_checkpoint: String,
}

// Reports counts, never content, and leaves the token in the variable `token_env` names.
pub fn run(
    home: &Path,
    token_env: &str,
    adapters: &AdapterRegistry,
    now_ms: i64,
) -> Result<Report, SourceError> {
    let url = adapters
        .get(TODOIST_SOURCE)
        .and_then(|adapter| adapter.descriptor().default_url)
        .ok_or_else(|| SourceError::Config("this build has no Todoist adapter".into()))?;
    let config = SourceConfig {
        kind: TODOIST_SOURCE.into(),
        url: Some(url.clone()),
        account: None,
        projects: None,
        exclude: Vec::new(),
        token_env: Some(token_env.to_string()),
        renames: Default::default(),
    };
    let token = credentials::resolve_token_option(token_env)
        .map_err(|err| SourceError::Config(err.to_string()))?;
    let load = || {
        Registry::load_from(home.to_path_buf()).map_err(|err| SourceError::Config(err.to_string()))
    };
    let quiet = |_: &str| {};
    let mut reg = load()?;
    let checked = check_source_with_adapters(&reg, SOURCE, config, None, false, adapters, &quiet)?;
    save_source(&mut reg, &checked, now_ms)?;
    let first = read(&load()?, adapters, now_ms)?;
    let second = read(&load()?, adapters, now_ms)?;
    if first != second {
        return Err(SourceError::Failed(format!(
            "two reads in a row differ: {first:?} and {second:?} — was the account changed meanwhile?"
        )));
    }
    let unknown_checkpoint = match Client::new(url, token).sync(Some("cadet-check")) {
        Ok(answer) if answer.full_sync => "a full answer".to_string(),
        Ok(_) => "changes only".to_string(),
        Err(err) if err.stale_checkpoint => format!("recognised as stale: {}", err.error),
        Err(err) => format!("NOT recognised as stale: {}", err.error),
    };
    let (projects, active, sub_tasks, recurring) = first;
    Ok(Report {
        projects,
        active,
        sub_tasks,
        recurring,
        unknown_checkpoint,
    })
}

fn read(
    reg: &Registry,
    adapters: &AdapterRegistry,
    now_ms: i64,
) -> Result<(usize, usize, usize, usize), SourceError> {
    refresh_source_with_adapters(reg, SOURCE, now_ms, adapters, &|_| {})?;
    let failed = |err: String| SourceError::Failed(err);
    let mut counts = (0, 0, 0, 0);
    for source in known_sources_with_adapters(reg, adapters)? {
        for known in source.projects.iter().filter(|project| project.listed) {
            let lock = cadet_registry::lock_project(&reg.root, &known.project.id, |_| {})
                .map_err(|err| failed(err.to_string()))?;
            let opened = open_project_with_adapters(reg, &known.project, &lock, None, adapters)
                .map_err(|err| failed(err.to_string()))?;
            opened
                .app
                .reconcile(now_ms)
                .map_err(|err| failed(err.to_string()))?;
            let index = cadet_store_sqlite::SqliteIndex::open(&reg.index_path())?;
            let tasks = index.list_cached_tasks(&known.project.id)?;
            let active: Vec<_> = tasks.iter().filter(|task| task.state == "open").collect();
            counts.0 += 1;
            counts.1 += active.len();
            counts.2 += active.iter().filter(|task| task.parent.is_some()).count();
            counts.3 += active
                .iter()
                .filter(|task| task.fields.contains_key("repeats"))
                .count();
        }
    }
    Ok(counts)
}
