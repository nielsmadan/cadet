use crate::{SourceError, credentials};
use cadet_backend_remote::RemoteServer;
use cadet_registry::{CadetSource, Project, Registry};
use cadet_store_sqlite::SqliteIndex;

#[derive(Debug, Clone)]
pub struct KnownProject {
    pub project: Project,
    // False once the source has answered without it. It may be unavailable for a while or gone.
    pub listed: bool,
    pub synced_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct KnownSource {
    pub name: String,
    pub config: Result<CadetSource, String>,
    pub synced_ms: Option<i64>,
    pub projects: Vec<KnownProject>,
    // Ids that a local project of the same id takes precedence over.
    pub hidden: Vec<String>,
}

pub struct Found {
    pub project: Option<Project>,
    pub warnings: Vec<String>,
}

pub(crate) struct Answer {
    pub ids: Vec<String>,
    pub warnings: Vec<String>,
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
                projects: Vec::new(),
                hidden: Vec::new(),
            };
            let Ok(config) = &source.config else {
                return Ok(known);
            };
            let Some(saved) = index.listing(&source.name, &config.url)? else {
                return Ok(known);
            };
            known.synced_ms = Some(saved.synced_ms);
            for saved in saved.projects.iter().filter(|p| config.offers(&p.id)) {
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
                });
            }
            Ok(known)
        })
        .collect()
}

pub(crate) fn ask(
    name: &str,
    config: &CadetSource,
    token: credentials::Token,
) -> Result<Answer, SourceError> {
    let mut warnings = token.warnings;
    warnings.extend(credentials::insecure_url_warning(&config.url));
    let ids = RemoteServer::new(&config.url, token.value)
        .and_then(|server| server.project_ids())
        .map_err(|err| SourceError::from_backend(name, &err))?;
    Ok(Answer { ids, warnings })
}

fn ask_configured(reg: &Registry, name: &str) -> Result<Answer, SourceError> {
    let config = reg.source(name).map_err(SourceError::Config)?;
    let token = credentials::resolve_source_token(
        &reg.root,
        name,
        &config.url,
        config.token_env.as_deref(),
    )
    .map_err(SourceError::Config)?;
    ask(name, config, token)
}

pub(crate) fn save_answer(
    reg: &Registry,
    name: &str,
    ids: &[String],
    now_ms: i64,
) -> Result<(), SourceError> {
    let config = reg.source(name).map_err(SourceError::Config)?;
    SqliteIndex::open(&reg.index_path())?.record_listing(name, &config.url, ids, now_ms)?;
    Ok(())
}

pub fn refresh_source(reg: &Registry, name: &str, now_ms: i64) -> Result<Vec<String>, SourceError> {
    let answer = ask_configured(reg, name)?;
    save_answer(reg, name, &answer.ids, now_ms)?;
    Ok(answer.warnings)
}

// Asks every source at once, so several that do not answer cost no more than one.
pub fn refresh_sources(
    reg: &Registry,
    now_ms: i64,
) -> Vec<(String, Result<Vec<String>, SourceError>)> {
    let answers: Vec<_> = std::thread::scope(|scope| {
        let asked: Vec<_> = reg
            .sources
            .iter()
            .map(|source| {
                let name = source.name.as_str();
                (name, scope.spawn(move || ask_configured(reg, name)))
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
            let saved = answer.and_then(|answer| {
                save_answer(reg, name, &answer.ids, now_ms)?;
                Ok(answer.warnings)
            });
            (name.to_string(), saved)
        })
        .collect()
}

// Asks the source only for a project it has not listed before.
pub fn find_project(reg: &Registry, id: &str, now_ms: i64) -> Result<Found, SourceError> {
    let found = |project, warnings| Ok(Found { project, warnings });
    if let Some(project) = reg.find(id) {
        return found(Some(project.clone()), Vec::new());
    }
    let Some((source, wanted)) = reg.split_source_id(id) else {
        return found(None, Vec::new());
    };
    let project = reg
        .source_project(source, wanted)
        .map_err(SourceError::Config)?;
    let config = reg.source(source).map_err(SourceError::Config)?;
    let saved = SqliteIndex::open(&reg.index_path())?.listing(source, &config.url)?;
    if saved.is_some_and(|saved| saved.projects.iter().any(|p| p.id == wanted)) {
        return found(Some(project), Vec::new());
    }
    let answer = ask_configured(reg, source)?;
    save_answer(reg, source, &answer.ids, now_ms)?;
    if answer.ids.iter().any(|served| served == wanted) {
        return found(Some(project), answer.warnings);
    }
    let served: Vec<String> = answer
        .ids
        .iter()
        .filter(|served| config.offers(served))
        .map(|served| format!("{source}/{served}"))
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
