use cadet_app::App;
use cadet_backend_local_db::LocalDbBackend;
use cadet_backend_markdown::MarkdownBackend;
use cadet_core::{
    Backend, BackendError, ChangeSet, ProjectConfig, TaskFilter, TaskKey, TransferRecords,
};
use cadet_registry::{BackendKind, Project, Registry};
use cadet_sources::{ProjectNames, ServerKeys, SourceBackend, SourceError};
use cadet_store_sqlite::{SqliteIndex, TaskSummary};
use std::collections::{BTreeMap, BTreeSet};

type Error = Box<dyn std::error::Error>;

#[derive(Clone, Copy)]
pub(crate) enum CurrentProject<'a> {
    ExplicitFlag(&'a Project),
    Implicit(&'a Project),
    None,
}

impl<'a> CurrentProject<'a> {
    fn project(&self) -> Option<&'a Project> {
        match self {
            Self::ExplicitFlag(p) | Self::Implicit(p) => Some(p),
            Self::None => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct CommandSpec {
    pub hint: &'static str,
    pub is_transfer: bool,
    pub is_read_only: bool,
}

impl CommandSpec {
    pub(crate) const fn new(hint: &'static str) -> Self {
        Self {
            hint,
            is_transfer: false,
            is_read_only: false,
        }
    }

    pub(crate) const fn read_only(hint: &'static str) -> Self {
        Self {
            hint,
            is_transfer: false,
            is_read_only: true,
        }
    }

    pub(crate) const fn transfer() -> Self {
        Self {
            hint: "transfer",
            is_transfer: true,
            is_read_only: false,
        }
    }
}

pub(crate) fn remote_source_transfer_error(
    reg: &Registry,
    project_id: &str,
    source_name: &str,
) -> String {
    let adapters = crate::adapters();
    if reg.source(source_name).is_ok_and(|cfg| {
        !adapters
            .capabilities_for(cfg)
            .supports(cadet_core::Capability::TransferOut)
    }) {
        return format!("project `{project_id}` does not support transferring tasks out");
    }
    format!(
        "cannot transfer from remote project `{project_id}` — run `cadet transfer` on the machine that hosts source `{source_name}`"
    )
}

pub(crate) struct ResolvedProjectKey {
    pub project: Project,
    pub key: String,
    pub unreadable_projects: Vec<String>,
    pub prefix_assumed_keys: Vec<TaskKey>,
    pub pre_warnings: Vec<String>,
}

impl ResolvedProjectKey {
    fn plain(project: Project, key: String) -> Self {
        Self {
            project,
            key,
            unreadable_projects: Vec::new(),
            prefix_assumed_keys: Vec::new(),
            pre_warnings: Vec::new(),
        }
    }
}

pub(crate) struct ResolvedProjectKeys {
    pub project: Project,
    pub keys: Vec<String>,
    pub unreadable_projects: Vec<String>,
    pub prefix_assumed_keys: Vec<TaskKey>,
    pub pre_warnings: Vec<String>,
}

#[derive(Clone)]
struct PrefixScan {
    matches: Vec<Project>,
    unreadable: Vec<String>,
}

struct CurrentLiveKeys {
    keys: BTreeSet<TaskKey>,
    incomplete: Option<String>,
}

enum RemoteProbeState {
    Ready {
        backend: Box<dyn SourceBackend>,
        fresh_prefix: String,
        fresh_aliases: Vec<String>,
        live_keys: Option<CurrentLiveKeys>,
    },
    Unavailable {
        reason: crate::OfflineReason,
        detail: String,
    },
    Failed(String),
}

enum RemoteCurrentCheck {
    Stay,
    Ambiguous,
    NotPresent,
}

type ProjectPrefixes = (String, Vec<String>);

fn prefixes_match_ignore_case(prefixes: &ProjectPrefixes, wanted: &str) -> bool {
    prefixes.0.eq_ignore_ascii_case(wanted)
        || prefixes.1.iter().any(|a| a.eq_ignore_ascii_case(wanted))
}

struct LookupCache<'a> {
    reg: &'a Registry,
    index: Option<Option<SqliteIndex>>,
    source_projects: Option<(Vec<Project>, Vec<String>)>,
    current_prefixes: Option<Result<Option<ProjectPrefixes>, String>>,
    current_transfers: Option<Result<TransferRecords, String>>,
    current_live_keys: Option<Result<CurrentLiveKeys, String>>,
    remote_current_probe: Option<RemoteProbeState>,
    prefix_scans: BTreeMap<(Option<String>, String), PrefixScan>,
    qualified_projects: BTreeMap<String, Project>,
    pre_warnings: Vec<String>,
}

impl<'a> LookupCache<'a> {
    fn new(reg: &'a Registry) -> Self {
        Self {
            reg,
            index: None,
            source_projects: None,
            current_prefixes: None,
            current_transfers: None,
            current_live_keys: None,
            remote_current_probe: None,
            prefix_scans: BTreeMap::new(),
            qualified_projects: BTreeMap::new(),
            pre_warnings: Vec::new(),
        }
    }

    fn push_warning(&mut self, warning: String) {
        if !self.pre_warnings.contains(&warning) {
            self.pre_warnings.push(warning);
        }
    }

    fn index(&mut self) -> Result<Option<&SqliteIndex>, Error> {
        if self.index.is_none() {
            let opened = self.reg.open_index_if_present()?;
            self.index = Some(opened);
        }
        Ok(self.index.as_ref().and_then(|opt| opt.as_ref()))
    }

    fn current_prefixes(
        &mut self,
        cur: &Project,
    ) -> Result<&Result<Option<ProjectPrefixes>, String>, Error> {
        if self.current_prefixes.is_none() {
            self.current_prefixes = Some(self.project_prefixes(cur)?);
        }
        Ok(self.current_prefixes.as_ref().expect("populated above"))
    }

    fn project_prefixes(
        &mut self,
        project: &Project,
    ) -> Result<Result<Option<ProjectPrefixes>, String>, Error> {
        if let Some(prefix) = self.reg.client_prefix(&project.id) {
            return Ok(Ok(Some((prefix.to_string(), Vec::new()))));
        }
        let index = if project.backend == BackendKind::Remote {
            self.index()?
        } else {
            None
        };
        Ok(Registry::project_prefixes_with_index(project, index))
    }

    fn current_has_transfer_record(
        &mut self,
        cur: &Project,
        key: &TaskKey,
    ) -> Result<bool, String> {
        if self.current_transfers.is_none() {
            self.current_transfers = Some(load_project_transfers(cur));
        }
        match self.current_transfers.as_ref().expect("populated above") {
            Ok(transfers) => Ok(transfers_contain_key(transfers, key)),
            Err(err) => Err(err.clone()),
        }
    }

    fn current_has_live_key(&mut self, cur: &Project, key: &TaskKey) -> Result<bool, String> {
        if cur.backend == BackendKind::Remote {
            let Some(index) = self.index().map_err(|e| e.to_string())? else {
                return Ok(false);
            };
            return index
                .find_by_key(&cur.id, key)
                .map(|found| found.is_some())
                .map_err(|e| e.to_string());
        }
        if self.current_live_keys.is_none() {
            self.current_live_keys = Some(load_project_live_keys(cur));
        }
        match self.current_live_keys.as_ref().expect("populated above") {
            Ok(loaded) => {
                if loaded.keys.contains(key) {
                    Ok(true)
                } else if let Some(detail) = &loaded.incomplete {
                    Err(detail.clone())
                } else {
                    Ok(false)
                }
            }
            Err(err) => Err(err.clone()),
        }
    }

    fn source_projects(&mut self) -> Result<&(Vec<Project>, Vec<String>), Error> {
        if self.source_projects.is_none() {
            let reg = self.reg;
            let adapters = crate::adapters();
            let loaded = if !reg.sources.is_empty() {
                let index = self.index()?;
                cadet_sources::known_source_projects_with_index_and_adapters(reg, index, &adapters)?
            } else {
                cadet_sources::known_source_projects_with_index_and_adapters(reg, None, &adapters)?
            };
            self.source_projects = Some(loaded);
        }
        Ok(self.source_projects.as_ref().expect("populated above"))
    }

    fn cached_other_projects_with_key(
        &mut self,
        key: &TaskKey,
        exclude_id: Option<&str>,
    ) -> Result<Vec<String>, Error> {
        let (source_projects, _) = self.source_projects()?.clone();
        let known: BTreeSet<String> = self
            .reg
            .projects
            .iter()
            .chain(source_projects.iter())
            .map(|p| p.id.clone())
            .collect();
        let Some(index) = self.index()? else {
            return Ok(Vec::new());
        };
        let hits = index.projects_with_key(key)?;
        Ok(hits
            .into_iter()
            .filter(|id| {
                Some(id.as_str()) != exclude_id
                    && known.contains(id)
                    && self.reg.client_prefix(id).is_none()
            })
            .collect())
    }

    fn probe_remote_current(
        &mut self,
        cur: &Project,
        key: &TaskKey,
        command: CommandSpec,
        has_cached_config: bool,
        matched_others: &[Project],
    ) -> Result<RemoteCurrentCheck, Error> {
        if self.remote_current_probe.is_none() {
            let adapters = crate::adapters();
            let state = match cadet_sources::open_remote_with_adapters(self.reg, cur, &adapters) {
                Ok(opened) => {
                    for w in opened.warnings {
                        self.push_warning(format!("⚠ {}", crate::terminal_safe(&w)));
                    }
                    let backend = if command.is_read_only {
                        opened.backend.with_cached_read_timeout()
                    } else {
                        opened.backend
                    };
                    match backend.load_project() {
                        Ok(cfg) => RemoteProbeState::Ready {
                            backend,
                            fresh_prefix: cfg.prefix,
                            fresh_aliases: cfg.prefix_aliases,
                            live_keys: None,
                        },
                        Err(err) => classify_remote_backend_err(cur, err),
                    }
                }
                Err(err) => classify_remote_source_err(err),
            };
            self.remote_current_probe = Some(state);
        }

        let probe_err = match self.remote_current_probe.as_mut().expect("populated above") {
            RemoteProbeState::Ready {
                backend,
                fresh_prefix,
                fresh_aliases,
                live_keys,
            } => {
                if fresh_prefix.eq_ignore_ascii_case(&key.prefix)
                    || fresh_aliases
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(&key.prefix))
                {
                    return Ok(RemoteCurrentCheck::Stay);
                }
                match backend.lookup_remote_transfer(key) {
                    Ok(Some(_)) => return Ok(RemoteCurrentCheck::Stay),
                    Ok(None) => {}
                    Err(err) => {
                        let next = classify_remote_backend_err(cur, err);
                        self.remote_current_probe = Some(next);
                        return self.handle_remote_probe_failure(
                            cur,
                            key,
                            command,
                            has_cached_config,
                            matched_others,
                        );
                    }
                }
                if live_keys.is_none() {
                    match backend.scan(None) {
                        Ok(scan) => {
                            *live_keys = Some(live_keys_from_scan(cur, None, scan));
                        }
                        Err(err) => {
                            let next = classify_remote_backend_err(cur, err);
                            self.remote_current_probe = Some(next);
                            return self.handle_remote_probe_failure(
                                cur,
                                key,
                                command,
                                has_cached_config,
                                matched_others,
                            );
                        }
                    }
                }
                let loaded = live_keys.as_ref().expect("populated above");
                if loaded.keys.contains(key) {
                    return Ok(RemoteCurrentCheck::Ambiguous);
                }
                if let Some(detail) = &loaded.incomplete {
                    return Err(unreadable_current_with_targets(
                        key,
                        &cur.id,
                        detail,
                        matched_others,
                    ));
                }
                return Ok(RemoteCurrentCheck::NotPresent);
            }
            RemoteProbeState::Unavailable { .. } | RemoteProbeState::Failed(_) => true,
        };
        if probe_err {
            return self.handle_remote_probe_failure(
                cur,
                key,
                command,
                has_cached_config,
                matched_others,
            );
        }
        Ok(RemoteCurrentCheck::NotPresent)
    }

    fn handle_remote_probe_failure(
        &mut self,
        cur: &Project,
        key: &TaskKey,
        command: CommandSpec,
        has_cached_config: bool,
        matched_others: &[Project],
    ) -> Result<RemoteCurrentCheck, Error> {
        let state = self.remote_current_probe.as_ref().expect("populated above");
        match state {
            RemoteProbeState::Unavailable { reason, detail } => {
                if command.is_read_only && has_cached_config {
                    let reason = reason.clone();
                    let as_of_ms = self
                        .index()?
                        .and_then(|idx| idx.last_sync(&cur.id).ok().flatten());
                    let mut warnings = Vec::new();
                    // the key may resolve in another project and be shown live — name the unreachable one
                    crate::collect_offline_warning(cur, as_of_ms, true, reason, &mut warnings);
                    for w in warnings {
                        self.push_warning(w);
                    }
                    let has_cached = match self.index()? {
                        Some(idx) => idx.find_by_key(&cur.id, key)?.is_some(),
                        None => false,
                    };
                    if has_cached {
                        Ok(RemoteCurrentCheck::Ambiguous)
                    } else {
                        Ok(RemoteCurrentCheck::NotPresent)
                    }
                } else {
                    Err(unreadable_current_with_targets(
                        key,
                        &cur.id,
                        detail,
                        matched_others,
                    ))
                }
            }
            RemoteProbeState::Failed(detail) => Err(unreadable_current_with_targets(
                key,
                &cur.id,
                detail,
                matched_others,
            )),
            RemoteProbeState::Ready { .. } => unreachable!(),
        }
    }

    fn scan_projects_for_prefix(
        &mut self,
        prefix: &str,
        exclude_id: Option<&str>,
    ) -> Result<PrefixScan, Error> {
        let cache_key = (exclude_id.map(str::to_string), prefix.to_ascii_lowercase());
        if let Some(cached) = self.prefix_scans.get(&cache_key) {
            return Ok(cached.clone());
        }

        let (source_projects, unreadable_sources) = self.source_projects()?.clone();
        let mut matches = Vec::new();
        let mut unreadable = unreadable_sources;
        let candidates: Vec<Project> = self
            .reg
            .projects
            .iter()
            .cloned()
            .chain(source_projects)
            .filter(|p| Some(p.id.as_str()) != exclude_id)
            .collect();

        for project in candidates {
            match self.project_prefixes(&project)? {
                Ok(Some(ref p)) if prefixes_match_ignore_case(p, prefix) => {
                    matches.push(project);
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    let index = self.index()?;
                    if cached_prefix_matches(index, &project.id, prefix)? {
                        matches.push(project);
                    } else {
                        unreadable.push(project.id);
                    }
                }
            }
        }
        matches.sort_by(|a, b| a.id.cmp(&b.id));
        unreadable.sort();
        unreadable.dedup();
        let scan = PrefixScan {
            matches,
            unreadable,
        };
        self.prefix_scans.insert(cache_key, scan.clone());
        Ok(scan)
    }

    fn find_qualified_project(&mut self, id: &str, command: CommandSpec) -> Result<Project, Error> {
        if let Some(cached) = self.qualified_projects.get(id) {
            return Ok(cached.clone());
        }
        if command.is_transfer
            && self.reg.find(id).is_none()
            && let Some((src_name, _)) = self.reg.split_source_id(id)
        {
            return Err(remote_source_transfer_error(self.reg, id, src_name).into());
        }
        let project = match crate::find_project(self.reg, id)? {
            Some(project) => project,
            None => {
                return Err(format!(
                    "unknown project `{id}` — configured project(s): {}",
                    crate::known_projects(self.reg)
                )
                .into());
            }
        };
        self.qualified_projects
            .insert(id.to_string(), project.clone());
        Ok(project)
    }
}

pub(crate) fn split_qualified_key(named: &str) -> Option<(&str, &str)> {
    let (project, key_str) = named.rsplit_once('/')?;
    if project.is_empty()
        || project.chars().any(char::is_whitespace)
        || key_str.chars().any(char::is_whitespace)
    {
        return None;
    }
    TaskKey::parse(key_str)?;
    Some((project, key_str))
}

pub(crate) fn parse_bare_full_key(named: &str) -> Option<TaskKey> {
    if named.chars().any(char::is_whitespace) || named.contains('/') {
        return None;
    }
    TaskKey::parse(named)
}

fn classify_remote_source_err(err: SourceError) -> RemoteProbeState {
    let detail = err.to_string();
    match err {
        SourceError::Unreachable(msg) => RemoteProbeState::Unavailable {
            reason: crate::OfflineReason::Unreachable(msg),
            detail,
        },
        SourceError::ProjectUnavailable(msg) => RemoteProbeState::Unavailable {
            reason: crate::OfflineReason::ProjectUnavailable(msg),
            detail,
        },
        SourceError::RateLimited { message, .. } => RemoteProbeState::Unavailable {
            reason: crate::OfflineReason::Unreachable(message),
            detail,
        },
        SourceError::AccessLost(msg) => RemoteProbeState::Unavailable {
            reason: crate::OfflineReason::AccessLost(msg),
            detail,
        },
        SourceError::ProjectDeleted(msg) => RemoteProbeState::Unavailable {
            reason: crate::OfflineReason::ProjectDeleted(msg),
            detail,
        },
        _ => RemoteProbeState::Failed(detail),
    }
}

fn classify_remote_backend_err(project: &Project, err: BackendError) -> RemoteProbeState {
    let detail = match project.source.as_deref() {
        Some(source)
            if matches!(
                err,
                BackendError::Unavailable(_)
                    | BackendError::ProjectUnavailable(_)
                    | BackendError::RateLimited { .. }
                    | BackendError::AccessLost(_)
                    | BackendError::ProjectDeleted(_)
                    | BackendError::TokenRejected
            ) =>
        {
            SourceError::from_backend(source, &err).to_string()
        }
        _ => err.to_string(),
    };
    match err {
        BackendError::Unavailable(msg) => RemoteProbeState::Unavailable {
            reason: crate::OfflineReason::Unreachable(msg),
            detail,
        },
        BackendError::ProjectUnavailable(msg) => RemoteProbeState::Unavailable {
            reason: crate::OfflineReason::ProjectUnavailable(msg),
            detail,
        },
        BackendError::RateLimited { reason, .. } => RemoteProbeState::Unavailable {
            reason: crate::OfflineReason::Unreachable(reason),
            detail,
        },
        BackendError::AccessLost(msg) => RemoteProbeState::Unavailable {
            reason: crate::OfflineReason::AccessLost(msg),
            detail,
        },
        BackendError::ProjectDeleted(msg) => RemoteProbeState::Unavailable {
            reason: crate::OfflineReason::ProjectDeleted(msg),
            detail,
        },
        _ => RemoteProbeState::Failed(detail),
    }
}

fn transfers_contain_key(transfers: &TransferRecords, key: &TaskKey) -> bool {
    transfers.records.iter().any(|r| r.from_key == *key)
        || transfers.malformed.iter().any(|(path, _)| {
            std::path::Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(TaskKey::parse)
                .as_ref()
                == Some(key)
        })
}

fn load_project_transfers(project: &Project) -> Result<TransferRecords, String> {
    match project.backend {
        BackendKind::Markdown => {
            let place = project
                .place()
                .ok_or_else(|| format!("project `{}` has no path", project.id))?;
            MarkdownBackend::new(place.store)
                .list_transfers()
                .map_err(|e| e.to_string())
        }
        BackendKind::LocalDb => {
            let place = project
                .place()
                .ok_or_else(|| format!("project `{}` has no path", project.id))?;
            let backend = LocalDbBackend::open_read_only(&place).map_err(|e| e.to_string())?;
            backend.list_transfers().map_err(|e| e.to_string())
        }
        BackendKind::Remote => Ok(TransferRecords::default()),
    }
}

fn frontmatter_key(raw: &str) -> Option<TaskKey> {
    let mut lines = raw.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("key:") {
            let val = rest.trim().trim_matches(|c| c == '"' || c == '\'');
            return TaskKey::parse(val);
        }
    }
    None
}

fn load_project_live_keys(project: &Project) -> Result<CurrentLiveKeys, String> {
    let place = project
        .place()
        .ok_or_else(|| format!("project `{}` has no path", project.id))?;
    let scan = match project.backend {
        BackendKind::Markdown => MarkdownBackend::new(place.store.clone())
            .scan(None)
            .map_err(|e| e.to_string())?,
        BackendKind::LocalDb => LocalDbBackend::open_read_only(&place)
            .map_err(|e| e.to_string())?
            .scan(None)
            .map_err(|e| e.to_string())?,
        BackendKind::Remote => unreachable!(),
    };
    let store_dir = (project.backend == BackendKind::Markdown).then_some(place.store.as_path());
    Ok(live_keys_from_scan(project, store_dir, scan))
}

fn live_keys_from_scan(
    project: &Project,
    markdown_store: Option<&std::path::Path>,
    scan: ChangeSet,
) -> CurrentLiveKeys {
    let ChangeSet::Snapshot {
        snapshot, tasks, ..
    } = scan
    else {
        return CurrentLiveKeys {
            keys: BTreeSet::new(),
            incomplete: Some(format!(
                "project `{}` answered with only its changes, not a full list of tasks",
                project.id
            )),
        };
    };
    let mut keys: BTreeSet<TaskKey> = tasks.values().map(|task| task.key.clone()).collect();
    keys.extend(snapshot.unreadable_keys);
    let mut incomplete = (!snapshot.complete).then(|| {
        format!(
            "project `{}` has unreadable or unmaterialised files",
            project.id
        )
    });
    if let Some(store) = markdown_store {
        for obs in snapshot.observed.iter().filter(|o| o.uid.is_none()) {
            match std::fs::read_to_string(store.join(&obs.path)) {
                Ok(raw) => {
                    if let Some(k) = frontmatter_key(&raw) {
                        keys.insert(k);
                    }
                }
                Err(err) => {
                    incomplete.get_or_insert_with(|| format!("{}: {err}", obs.path));
                }
            }
        }
    }
    CurrentLiveKeys { keys, incomplete }
}

fn cached_prefix_matches(
    index: Option<&SqliteIndex>,
    project_id: &str,
    prefix: &str,
) -> Result<bool, Error> {
    let Some(index) = index else {
        return Ok(false);
    };
    if let Some(raw) = index.cached_project_config(project_id)?
        && let Ok(cfg) = ProjectConfig::parse(&raw)
    {
        return Ok(cfg.has_prefix_ignore_case(prefix));
    }
    Ok(index.has_key_prefix(project_id, prefix)?)
}

fn unreadable_current_error(key: &TaskKey, project_id: &str, detail: &str) -> Error {
    format!(
        "cannot check whether {key} belongs to current project `{project_id}`: {detail} — fix that project or name the target explicitly (e.g. `<project>/{key}` or `--project <project>`)"
    )
    .into()
}

fn unreadable_current_with_targets(
    key: &TaskKey,
    project_id: &str,
    detail: &str,
    matched_others: &[Project],
) -> Error {
    let target_hint = match matched_others {
        [only] => format!("`{}/{key}` or `--project {}`", only.id, only.id),
        many if !many.is_empty() => {
            let ways: Vec<String> = many.iter().map(|p| format!("`{}/{key}`", p.id)).collect();
            ways.join(" or ")
        }
        _ => format!("`<project>/{key}` or `--project <project>`"),
    };
    format!(
        "cannot check whether {key} belongs to current project `{project_id}`: {detail} — pass {target_hint} to name the target explicitly"
    )
    .into()
}

fn missing_key_from_error(err: &Error) -> Option<TaskKey> {
    if let Some(cadet_app::AppError::NoSuchKey(k)) = err.downcast_ref::<cadet_app::AppError>() {
        return TaskKey::parse(k.trim());
    }
    let msg = err.to_string();
    let rest = msg.strip_prefix("no task with key ")?;
    let token = rest
        .split(|c: char| c.is_whitespace() || c == ';' || c == ':' || c == '(')
        .next()?;
    TaskKey::parse(token)
}

pub(crate) fn annotate_explicit_project_missing_key(
    reg: &Registry,
    cur: &Project,
    command: CommandSpec,
    err: Error,
) -> Error {
    let Some(key) = missing_key_from_error(&err) else {
        return err;
    };
    let mut cache = LookupCache::new(reg);
    if let Ok(Ok(Some(cur_prefixes))) = cache.current_prefixes(cur)
        && prefixes_match_ignore_case(cur_prefixes, &key.prefix)
    {
        return err;
    }
    let Ok(scan) = cache.scan_projects_for_prefix(&key.prefix, Some(&cur.id)) else {
        return err;
    };
    let hint = command.hint;
    match scan.matches.as_slice() {
        [] => err,
        [other] if command.is_transfer && other.backend == BackendKind::Remote => {
            if let Some(src_name) = other.source.as_deref() {
                return format!(
                    "{key} belongs to remote project `{}`, not `{}` — run `cadet transfer` on the machine that hosts source `{src_name}`",
                    other.id, cur.id
                )
                .into();
            }
            format!(
                "{key} belongs to remote project `{}`, not `{}` — run `cadet transfer` on the machine that stores `{}`",
                other.id, cur.id, other.id
            )
            .into()
        }
        [other] => format!(
            "{key} belongs to project `{}`, not `{}` — run `cadet {hint} {key}` or `cadet --project {} {hint} {key}`",
            other.id, cur.id, other.id
        )
        .into(),
        many => {
            let ids: Vec<&str> = many.iter().map(|p| p.id.as_str()).collect();
            let cmds: Vec<String> = many
                .iter()
                .map(|p| format!("`cadet --project {} {hint} {key}`", p.id))
                .collect();
            format!(
                "{key} belongs to another project ({}), not `{}` — run {}",
                ids.join(", "),
                cur.id,
                cmds.join(" or ")
            )
            .into()
        }
    }
}

pub(crate) fn annotate_missing_key(err: Error, unreadable: &[String]) -> Error {
    if unreadable.is_empty() {
        return err;
    }
    let is_missing = err
        .downcast_ref::<cadet_app::AppError>()
        .is_some_and(|e| matches!(e, cadet_app::AppError::NoSuchKey(_)))
        || err.to_string().starts_with("no task with key ");
    if !is_missing {
        return err;
    }
    format!(
        "{err} (could not read project(s): {})",
        unreadable.join(", ")
    )
    .into()
}

pub(crate) fn resolve_project_for_key(
    reg: &Registry,
    raw_key: &str,
    current: CurrentProject<'_>,
    command: CommandSpec,
) -> Result<ResolvedProjectKey, Error> {
    let mut cache = LookupCache::new(reg);
    let mut resolved = resolve_project_for_key_cached(&mut cache, raw_key, current, command)?;
    resolved.pre_warnings = cache.pre_warnings;
    Ok(resolved)
}

pub(crate) fn resolve_project_for_keys(
    reg: &Registry,
    raw_keys: &[String],
    current: CurrentProject<'_>,
    command: CommandSpec,
) -> Result<ResolvedProjectKeys, Error> {
    let mut cache = LookupCache::new(reg);
    let mut chosen: Option<Project> = None;
    let mut keys = Vec::with_capacity(raw_keys.len());
    let mut unreadable_projects = Vec::new();
    let mut prefix_assumed_keys = Vec::new();
    for raw in raw_keys {
        let resolved = resolve_project_for_key_cached(&mut cache, raw, current, command)?;
        match &chosen {
            None => chosen = Some(resolved.project),
            Some(first) if first.id != resolved.project.id => {
                return Err(format!(
                    "keys belong to different projects (`{}`, `{}`) — run one command per project",
                    first.id, resolved.project.id
                )
                .into());
            }
            Some(_) => {}
        }
        keys.push(resolved.key);
        for id in resolved.unreadable_projects {
            if !unreadable_projects.contains(&id) {
                unreadable_projects.push(id);
            }
        }
        for k in resolved.prefix_assumed_keys {
            if !prefix_assumed_keys.contains(&k) {
                prefix_assumed_keys.push(k);
            }
        }
    }
    let project = match chosen {
        Some(p) => p,
        None => match current.project() {
            Some(p) => p.clone(),
            None => return Err(crate::dirmatch::no_project_error(reg).into()),
        },
    };
    Ok(ResolvedProjectKeys {
        project,
        keys,
        unreadable_projects,
        prefix_assumed_keys,
        pre_warnings: cache.pre_warnings,
    })
}

fn resolve_project_for_key_cached(
    cache: &mut LookupCache<'_>,
    raw_key: &str,
    current: CurrentProject<'_>,
    command: CommandSpec,
) -> Result<ResolvedProjectKey, Error> {
    check_not_blank(raw_key)?;
    let named = raw_key.trim();

    if let Some((proj_id, key_str)) = split_qualified_key(named) {
        return resolve_qualified(cache, named, proj_id, key_str, current, command);
    }

    let Some(key) = (if number(named).is_some() {
        None
    } else {
        parse_bare_full_key(named)
    }) else {
        return match current.project() {
            Some(project) => Ok(ResolvedProjectKey::plain(
                project.clone(),
                raw_key.to_string(),
            )),
            None => Err(crate::dirmatch::no_project_error(cache.reg).into()),
        };
    };

    if !matches!(current, CurrentProject::ExplicitFlag(_)) {
        cache.reg.check_renames()?;
    }
    let resolved = match current {
        CurrentProject::ExplicitFlag(cur) => {
            return Ok(ResolvedProjectKey::plain(cur.clone(), raw_key.to_string()));
        }
        CurrentProject::Implicit(cur) => {
            resolve_implicit_project(cache, raw_key, &key, cur, command)
        }
        CurrentProject::None => resolve_by_prefix(cache, raw_key, &key, None, false, command),
    }?;
    if let Some(prefix) = cache.reg.client_prefix(&resolved.project.id)
        && key.prefix != prefix
    {
        return Err(format!(
            "no task with key {key}; did you mean {prefix}-{}?",
            key.number
        )
        .into());
    }
    Ok(resolved)
}

fn resolve_qualified(
    cache: &mut LookupCache<'_>,
    named: &str,
    proj_id: &str,
    key_str: &str,
    current: CurrentProject<'_>,
    command: CommandSpec,
) -> Result<ResolvedProjectKey, Error> {
    if let CurrentProject::ExplicitFlag(cur) = current
        && cur.id != proj_id
    {
        return Err(format!(
            "key `{named}` names project `{proj_id}`, which conflicts with `--project {}` — drop `--project` or pass `--project {proj_id}`",
            cur.id
        )
        .into());
    }
    let project = if let Some(cur) = current.project()
        && cur.id == proj_id
    {
        cur.clone()
    } else {
        cache.find_qualified_project(proj_id, command)?
    };
    Ok(ResolvedProjectKey::plain(project, key_str.to_string()))
}

fn resolve_implicit_project(
    cache: &mut LookupCache<'_>,
    raw_key: &str,
    key: &TaskKey,
    cur: &Project,
    command: CommandSpec,
) -> Result<ResolvedProjectKey, Error> {
    let has_cached_config = match cache.current_prefixes(cur)?.clone() {
        Ok(Some(prefixes)) if prefixes_match_ignore_case(&prefixes, &key.prefix) => {
            if cache
                .reg
                .sources
                .iter()
                .flat_map(|source| cache.reg.client_prefixes(&source.name))
                .any(|(_, prefix)| prefix.eq_ignore_ascii_case(&key.prefix))
            {
                let scan = cache.scan_projects_for_prefix(&key.prefix, None)?;
                if scan.matches.len() > 1
                    && scan
                        .matches
                        .iter()
                        .any(|project| cache.reg.client_prefix(&project.id).is_some())
                {
                    return Err(ambiguous(key, scan.matches.iter().map(|p| p.id.as_str())));
                }
            }
            return Ok(ResolvedProjectKey::plain(cur.clone(), raw_key.to_string()));
        }
        Ok(Some(_)) => true,
        Ok(None) => false,
        Err(err) => return Err(unreadable_current_error(key, &cur.id, &err)),
    };
    if cur.backend == BackendKind::Remote {
        return resolve_by_prefix(cache, raw_key, key, Some(cur), has_cached_config, command);
    }
    match cache.current_has_transfer_record(cur, key) {
        Ok(true) => Ok(ResolvedProjectKey::plain(cur.clone(), raw_key.to_string())),
        Ok(false) => resolve_by_prefix(cache, raw_key, key, Some(cur), true, command),
        Err(err) => Err(unreadable_current_error(key, &cur.id, &err)),
    }
}

fn ambiguous<'a>(key: &TaskKey, ids: impl Iterator<Item = &'a str>) -> Error {
    let ways: Vec<_> = ids.map(|id| format!("{id}/{key}")).collect();
    format!(
        "{key} matches multiple projects — write {}",
        ways.join(", ")
    )
    .into()
}

fn resolve_by_prefix(
    cache: &mut LookupCache<'_>,
    raw_key: &str,
    key: &TaskKey,
    current: Option<&Project>,
    current_has_cached_config: bool,
    command: CommandSpec,
) -> Result<ResolvedProjectKey, Error> {
    let exclude = current.map(|p| p.id.as_str());
    let scan = cache.scan_projects_for_prefix(&key.prefix, exclude)?;
    if !scan.matches.is_empty() {
        let mut current_conflicts = false;
        if let Some(cur) = current.filter(|p| cache.reg.client_prefix(&p.id).is_none()) {
            if cur.backend == BackendKind::Remote {
                match cache.probe_remote_current(
                    cur,
                    key,
                    command,
                    current_has_cached_config,
                    &scan.matches,
                )? {
                    RemoteCurrentCheck::Stay
                        if scan
                            .matches
                            .iter()
                            .any(|project| cache.reg.client_prefix(&project.id).is_some()) =>
                    {
                        current_conflicts = true;
                    }
                    RemoteCurrentCheck::Stay => {
                        return Ok(ResolvedProjectKey::plain(cur.clone(), raw_key.to_string()));
                    }
                    RemoteCurrentCheck::Ambiguous => {
                        current_conflicts = true;
                    }
                    RemoteCurrentCheck::NotPresent => {}
                }
            } else {
                match cache.current_has_live_key(cur, key) {
                    Ok(true) => current_conflicts = true,
                    Ok(false) => {}
                    Err(err) => return Err(unreadable_current_error(key, &cur.id, &err)),
                }
            }
        }
        let mut other_ids: Vec<String> = scan.matches.iter().map(|p| p.id.clone()).collect();
        for id in cache.cached_other_projects_with_key(key, exclude)? {
            if !other_ids.contains(&id) {
                other_ids.push(id);
            }
        }
        other_ids.sort();
        if current_conflicts && let Some(cur) = current {
            other_ids.insert(0, cur.id.clone());
        }
        if other_ids.len() > 1 {
            return Err(ambiguous(key, other_ids.iter().map(String::as_str)));
        }
        return Ok(ResolvedProjectKey {
            project: scan.matches[0].clone(),
            key: raw_key.to_string(),
            unreadable_projects: scan.unreadable,
            prefix_assumed_keys: vec![key.clone()],
            pre_warnings: Vec::new(),
        });
    }
    match current {
        Some(cur) if let Some(prefix) = cache.reg.client_prefix(&cur.id) => Err(format!(
            "no task with key {key} — keys in `{}` now start with `{prefix}`",
            cur.id
        )
        .into()),
        Some(cur) => Ok(ResolvedProjectKey {
            project: cur.clone(),
            key: raw_key.to_string(),
            unreadable_projects: scan.unreadable,
            prefix_assumed_keys: Vec::new(),
            pre_warnings: Vec::new(),
        }),
        None => {
            if cache.reg.projects.is_empty() && cache.reg.sources.is_empty() {
                return Err(crate::dirmatch::no_project_error(cache.reg).into());
            }
            let unreadable_note = if scan.unreadable.is_empty() {
                String::new()
            } else {
                format!(
                    " (could not read project(s): {})",
                    scan.unreadable.join(", ")
                )
            };
            Err(format!(
                "no task with key {key}: no project with key prefix `{}`{unreadable_note} — configured project(s): {}",
                key.prefix,
                crate::known_projects(cache.reg)
            )
            .into())
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Titles {
    Match,
    Refuse,
}

pub(crate) fn resolve_keys(
    reg: &Registry,
    app: &App,
    names: &ProjectNames,
    raw: &[String],
    titles: Titles,
) -> Result<Vec<TaskKey>, Error> {
    let mut keys = None;
    raw.iter()
        .map(|raw| resolve_key(reg, app, names, raw, titles, &mut keys))
        .collect()
}

pub(crate) fn parse_key(
    reg: &Registry,
    app: &App,
    names: &ProjectNames,
    raw: &str,
) -> Result<TaskKey, Error> {
    resolve_key(reg, app, names, raw, Titles::Match, &mut None)
}

pub(crate) fn resolve_key(
    reg: &Registry,
    app: &App,
    names: &ProjectNames,
    raw: &str,
    titles: Titles,
    keys: &mut Option<ServerKeys>,
) -> Result<TaskKey, Error> {
    match resolve_with_keys(app, names, raw, titles, keys)? {
        KeyMatch::Found(key) => Ok(key),
        KeyMatch::Moved(moved) => Err(moved_error(reg, names, &moved)),
    }
}

fn moved_error(reg: &Registry, names: &ProjectNames, moved: &cadet_app::ResolvedTransfer) -> Error {
    let from_key = names.client_key(&moved.from_key);
    match moved.last_known() {
        Some((dest_project, dest_key)) if moved.from_standalone_remote => format!(
            "{from_key} moved to project `{dest_project}` ({dest_key}) on that remote server"
        )
        .into(),
        Some((dest_project, dest_key)) => {
            let destination = ProjectNames::new(reg, dest_project);
            let dest_key = destination.client_key(dest_key);
            let mut cache = LookupCache::new(reg);
            let unique_match = cache
                .scan_projects_for_prefix(&dest_key.prefix, None)
                .ok()
                .is_some_and(
                    |scan| matches!(scan.matches.as_slice(), [only] if only.id == dest_project),
                );
            let how = if unique_match {
                format!("with {dest_key}")
            } else if reg.find(dest_project).is_some()
                || reg.split_source_id(dest_project).is_some()
            {
                format!("with {dest_project}/{dest_key}")
            } else {
                format!("in project `{dest_project}` with key {dest_key}")
            };
            format!("{from_key} moved to {dest_project}/{dest_key} — run this command {how}").into()
        }
        None => format!("{from_key} moved to a project this server does not show").into(),
    }
}

pub(crate) enum KeyMatch {
    Found(TaskKey),
    Moved(Box<cadet_app::ResolvedTransfer>),
}

pub(crate) fn resolve(
    app: &App,
    names: &ProjectNames,
    raw: &str,
    titles: Titles,
) -> Result<KeyMatch, Error> {
    resolve_with_keys(app, names, raw, titles, &mut None)
}

fn resolve_with_keys(
    app: &App,
    names: &ProjectNames,
    raw: &str,
    titles: Titles,
    keys: &mut Option<ServerKeys>,
) -> Result<KeyMatch, Error> {
    let input = server_input(app, names, raw, None, keys)?;
    if let Some(key) = exact(app, &input)? {
        return Ok(KeyMatch::Found(key));
    }
    if let Some(key) = exact_alias(app, &input)? {
        return Ok(KeyMatch::Found(key));
    }
    if let Some(moved) = lookup_transferred(app, &input)? {
        return Ok(KeyMatch::Moved(Box::new(moved)));
    }
    let cfg = app.load_project()?;
    Ok(KeyMatch::Found(find(
        &input,
        &cfg.prefix,
        &cfg.prefix_aliases,
        &app.list(true)?,
        titles,
        names,
    )?))
}

fn lookup_transferred(app: &App, raw: &str) -> Result<Option<cadet_app::ResolvedTransfer>, Error> {
    let named = raw.trim();
    let resolved = if let Some(key) = TaskKey::parse(named) {
        app.resolve_transferred_key(&key)?
    } else if let Some(num_str) = number(named)
        && let Ok(num) = num_str.parse::<u32>()
    {
        app.resolve_transferred_number(num)?
    } else {
        None
    };
    if let Some(moved) = resolved {
        match app.get_by_key(&moved.from_key) {
            Ok(_) => return Ok(None),
            Err(cadet_app::AppError::NoSuchKey(_)) => return Ok(Some(moved)),
            Err(err) => return Err(err.into()),
        }
    }
    Ok(None)
}

pub(crate) fn parse_number(named: &str) -> Option<&str> {
    number(named)
}

pub(crate) fn key_for_number(
    app: &App,
    names: &ProjectNames,
    number: u32,
    keys: &mut Option<ServerKeys>,
) -> Result<TaskKey, Error> {
    let Some(prefix) = names.prefix() else {
        return Ok(TaskKey::new(app.load_project()?.prefix, number));
    };
    Ok(names.server_key(app, &TaskKey::new(prefix, number), None, keys)?)
}

pub(crate) fn parse_key_refusing_titles(
    raw: &str,
    prefix: &str,
    aliases: &[String],
    tasks: &[TaskSummary],
) -> Result<TaskKey, String> {
    check_not_blank(raw)?;
    let named = raw.trim();
    if let Some(num_str) = number(named) {
        let own = num_str.parse::<u32>().ok().map(|n| TaskKey::new(prefix, n));
        if let Some(own_key) = own {
            if tasks.iter().any(|t| t.key == own_key) {
                return Ok(own_key);
            }
            if let Some(other) = tasks.iter().find(|t| t.key.number == own_key.number) {
                return Err(format!(
                    "no task with key {own_key}; did you mean {}?",
                    other.key
                ));
            }
            return Ok(own_key);
        }
        return Err(format!("no task with key {prefix}-{num_str}"));
    }
    if let Some(key) = TaskKey::parse(named)
        && !tasks.iter().any(|t| t.key == key)
        && aliases.iter().any(|a| a == &key.prefix)
    {
        let canonical = TaskKey::new(prefix, key.number);
        if tasks.iter().any(|t| t.key == canonical) {
            return Ok(canonical);
        }
    }
    find(
        raw,
        prefix,
        aliases,
        tasks,
        Titles::Refuse,
        &ProjectNames::default(),
    )
}

fn server_input<'a>(
    app: &App,
    names: &ProjectNames,
    raw: &'a str,
    cached_prefix: Option<&str>,
    keys: &mut Option<ServerKeys>,
) -> Result<std::borrow::Cow<'a, str>, Error> {
    let unchanged = std::borrow::Cow::Borrowed(raw);
    let Some(prefix) = names.prefix() else {
        return Ok(unchanged);
    };
    let Some(key) = TaskKey::parse(raw.trim()).or_else(|| {
        number(raw.trim())?
            .parse()
            .ok()
            .map(|number| TaskKey::new(prefix, number))
    }) else {
        return Ok(unchanged);
    };
    if !key.prefix.eq_ignore_ascii_case(prefix) {
        return Ok(unchanged);
    }
    Ok(std::borrow::Cow::Owned(
        names
            .server_key(app, &key, cached_prefix, keys)?
            .to_string(),
    ))
}

pub(crate) fn parse_key_cached(
    app: &App,
    names: &ProjectNames,
    raw: &str,
    prefix: &str,
) -> Result<TaskKey, Error> {
    let input = server_input(app, names, raw, Some(prefix), &mut None)?;
    if let Some(key) = exact(app, &input)? {
        return Ok(key);
    }
    if let Some(key) = exact_cached_alias(app, &input)? {
        return Ok(key);
    }
    let aliases = app
        .load_cached_project()
        .ok()
        .map(|cfg| cfg.prefix_aliases)
        .unwrap_or_default();
    let tasks = app.list_cached_filtered(true, &TaskFilter::default())?;
    Ok(find(
        &input,
        prefix,
        &aliases,
        &tasks,
        Titles::Match,
        names,
    )?)
}

fn exact(app: &App, raw: &str) -> Result<Option<TaskKey>, Error> {
    check_not_blank(raw)?;
    Ok(match TaskKey::parse(raw.trim()) {
        Some(key) if app.has_key(&key)? => Some(key),
        _ => None,
    })
}

fn exact_alias(app: &App, raw: &str) -> Result<Option<TaskKey>, Error> {
    let Some(key) = TaskKey::parse(raw.trim()) else {
        return Ok(None);
    };
    let Some(canonical) = app.resolve_key_alias(&key)? else {
        return Ok(None);
    };
    Ok(app.has_key(&canonical)?.then_some(canonical))
}

fn exact_cached_alias(app: &App, raw: &str) -> Result<Option<TaskKey>, Error> {
    let Some(key) = TaskKey::parse(raw.trim()) else {
        return Ok(None);
    };
    let Some(canonical) = app.resolve_cached_key_alias(&key)? else {
        return Ok(None);
    };
    Ok(app.has_key(&canonical)?.then_some(canonical))
}

pub(crate) fn check_not_blank(raw: &str) -> Result<(), String> {
    if raw.trim().is_empty() {
        return Err("a task argument is empty; name a task by its key".into());
    }
    Ok(())
}

fn find(
    raw: &str,
    prefix: &str,
    aliases: &[String],
    tasks: &[TaskSummary],
    titles: Titles,
    names: &ProjectNames,
) -> Result<TaskKey, String> {
    let named = raw.trim();
    let unknown = |key: &str, other: Option<&TaskSummary>| {
        let hint = other.map(|t| format!("; did you mean {}?", names.client_key(&t.key)));
        format!("no task with key {key}{}", hint.unwrap_or_default())
    };

    if let Some(number) = number(named) {
        let own = number.parse().ok().map(|n| TaskKey::new(prefix, n));
        if let Some(task) = tasks.iter().find(|t| Some(&t.key) == own.as_ref()) {
            return Ok(task.key.clone());
        }
        let other = own.and_then(|own| tasks.iter().find(|t| t.key.number == own.number));
        let shown = names.prefix().unwrap_or(prefix);
        return Err(unknown(&format!("{shown}-{number}"), other));
    }

    if let Some(key) = TaskKey::parse(named) {
        let alias_ci = aliases
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(&key.prefix));
        let same = |t: &&TaskSummary| {
            t.key.number == key.number
                && (t.key.prefix.to_lowercase() == key.prefix.to_lowercase()
                    || (alias_ci && t.key.prefix == prefix))
        };
        // Without a hint the command itself reports the missing key.
        return match tasks.iter().find(same) {
            Some(task) if task.key != key => {
                Err(unknown(&names.client_key(&key).to_string(), Some(task)))
            }
            None if names.prefix().is_some() && key.prefix != prefix => Err(unknown(named, None)),
            _ => Ok(key),
        };
    }

    let start = raw.to_lowercase();
    let titled: Vec<_> = tasks
        .iter()
        .filter(|t| t.title.to_lowercase().starts_with(&start))
        .collect();
    let prefixes = tasks.iter().map(|t| t.key.prefix.as_str());
    let refused = if starts_like_a_key(
        named,
        prefixes
            .chain([prefix])
            .chain(aliases.iter().map(String::as_str))
            .chain(names.prefix()),
    ) {
        format!("`{raw}` starts like a key but is not one")
    } else if titles == Titles::Refuse {
        format!("`{raw}` is not a key or a key number, and this command does not take titles")
    } else {
        return match titled.as_slice() {
            [task] => Ok(task.key.clone()),
            [] => Err(format!("no task matching `{raw}`")),
            many => Err(format!(
                "`{raw}` matches {} tasks — be more specific",
                many.len()
            )),
        };
    };
    Err(match titled.as_slice() {
        [] => refused,
        [task] => format!(
            "{refused}; it is the start of the title of {}",
            names.client_key(&task.key)
        ),
        many => format!("{refused}; it is the start of {} titles", many.len()),
    })
}

fn number(named: &str) -> Option<&str> {
    let value = named.strip_prefix('+').unwrap_or(named);
    let digits = value.strip_prefix('-').unwrap_or(value);
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(value)
}

fn starts_like_a_key<'a>(named: &str, mut prefixes: impl Iterator<Item = &'a str>) -> bool {
    let lower = named.to_lowercase();
    if prefixes.any(|p| lower.starts_with(&format!("{}-", p.to_lowercase()))) {
        return true;
    }
    let end = named.find(|c: char| !(c.is_uppercase() || c.is_ascii_digit() || c == '-'));
    let head = &named[..end.unwrap_or(named.len())];
    head.match_indices('-').any(|(at, _)| {
        head[..at].contains(char::is_uppercase)
            && head[at + 1..].starts_with(|c: char| c.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cadet_core::Priority;

    fn tasks(rows: &[(&str, &str)]) -> Vec<TaskSummary> {
        rows.iter()
            .map(|(key, title)| TaskSummary {
                uid: key.to_string(),
                key: TaskKey::parse(key).unwrap(),
                title: title.to_string(),
                state: "todo".into(),
                due: None,
                priority: Priority::Normal,
                updated: None,
                tags: vec![],
                depends_on: vec![],
                parent: None,
                fields: Default::default(),
            })
            .collect()
    }

    fn look(raw: &str, prefix: &str, rows: &[(&str, &str)], titles: Titles) -> String {
        match find(
            raw,
            prefix,
            &[],
            &tasks(rows),
            titles,
            &ProjectNames::default(),
        ) {
            Ok(key) => key.to_string(),
            Err(error) => error,
        }
    }

    #[test]
    fn a_number_is_only_ever_the_projects_own_key_number() {
        let rows = [
            ("OTHER-1", "carried in"),
            ("DEMO-1", "first"),
            ("DEMO-2", "3 wishes"),
            ("DEMO-4", "4"),
            ("OTHER-7", "old prefix"),
        ];
        for titles in [Titles::Match, Titles::Refuse] {
            let look = |raw: &str| look(raw, "DEMO", &rows, titles);
            assert_eq!(look("1"), "DEMO-1");
            assert_eq!(look("001"), "DEMO-1");
            assert_eq!(look("+1"), "DEMO-1");
            assert_eq!(look(" 1\n"), "DEMO-1");
            assert_eq!(look("4"), "DEMO-4");
            assert_eq!(look("3"), "no task with key DEMO-3");
            assert_eq!(look("7"), "no task with key DEMO-7; did you mean OTHER-7?");
            assert_eq!(look("99999999999"), "no task with key DEMO-99999999999");
        }
    }

    #[test]
    fn a_minus_number_names_no_task() {
        let look = |raw: &str| look(raw, "DEMO", &[("DEMO-1", "-1 is a title")], Titles::Match);
        assert_eq!(look("-1"), "no task with key DEMO--1");
    }

    #[test]
    fn a_missing_key_names_the_one_in_another_case() {
        let look = |raw: &str| look(raw, "DEMO", &[("DEMO-1", "first")], Titles::Match);
        assert_eq!(
            look("demo-1"),
            "no task with key demo-1; did you mean DEMO-1?"
        );
        assert_eq!(look("demo-2"), "demo-2");
    }

    #[test]
    fn text_that_starts_like_a_key_never_picks_a_title() {
        for prefix in ["DEMO", "V2", "A-B", "low"] {
            let first = format!("{prefix}-1");
            let second = format!("{prefix}-2");
            let title = format!("{prefix}-1: write the tests");
            let rows = [(first.as_str(), "first"), (second.as_str(), title.as_str())];
            for raw in [
                format!("{prefix}-"),
                format!("{prefix}-1:"),
                title.to_lowercase(),
            ] {
                assert_eq!(
                    look(&raw, prefix, &rows, Titles::Match),
                    format!(
                        "`{raw}` starts like a key but is not one; it is the start of the title of {second}"
                    )
                );
            }
        }
        let rows = [("DEMO-1", "OTHER-1: ask them"), ("DEMO-2", "X-Y-12 part")];
        for raw in ["OTHER-1:", "X-Y-12 p"] {
            assert!(look(raw, "DEMO", &rows, Titles::Match).contains("starts like a key"));
        }
    }

    #[test]
    fn an_ordinary_title_with_a_dash_is_still_found() {
        let rows = [
            ("DEMO-1", "Follow-up 2 calls"),
            ("DEMO-2", "2026-12 report"),
            ("DEMO-3", "Demonstrate it"),
            ("DEMO-4", "X-ray"),
        ];
        let look = |raw: &str| look(raw, "DEMO", &rows, Titles::Match);
        assert_eq!(look("follow-up 2"), "DEMO-1");
        assert_eq!(look("2026-12 r"), "DEMO-2");
        assert_eq!(look("demo"), "DEMO-3");
        assert_eq!(look("X-r"), "DEMO-4");
    }

    #[test]
    fn a_command_without_titles_names_the_task_that_was_meant() {
        let rows = [("DEMO-1", "Fix login"), ("DEMO-2", "Fix logout")];
        let look = |raw: &str| look(raw, "DEMO", &rows, Titles::Refuse);
        let refused = |raw: &str, end: &str| {
            format!(
                "`{raw}` is not a key or a key number, and this command does not take titles{end}"
            )
        };
        assert_eq!(
            look("fix logi"),
            refused("fix logi", "; it is the start of the title of DEMO-1")
        );
        assert_eq!(look("Fix"), refused("Fix", "; it is the start of 2 titles"));
        assert_eq!(look("Nothing"), refused("Nothing", ""));
    }

    #[test]
    fn split_qualified_key_accepts_project_and_source_qualified_keys_only() {
        assert_eq!(
            split_qualified_key("cadet/CADET-4"),
            Some(("cadet", "CADET-4"))
        );
        assert_eq!(
            split_qualified_key("studio/cadet/CADET-4"),
            Some(("studio/cadet", "CADET-4"))
        );
        assert_eq!(
            split_qualified_key("my-proj/MY-PROJ-12"),
            Some(("my-proj", "MY-PROJ-12"))
        );
        assert_eq!(split_qualified_key("CADET-4"), None);
        assert_eq!(split_qualified_key("/CADET-4"), None);
        assert_eq!(split_qualified_key("cadet/12"), None);
        assert_eq!(split_qualified_key("Fix a/B-1"), None);
        assert_eq!(split_qualified_key("Add foo/bar"), None);
    }

    #[test]
    fn parse_bare_full_key_rejects_whitespace_and_slashes() {
        assert_eq!(
            parse_bare_full_key("CADET-4"),
            Some(TaskKey::new("CADET", 4))
        );
        assert_eq!(
            parse_bare_full_key("MY-APP-12"),
            Some(TaskKey::new("MY-APP", 12))
        );
        assert_eq!(parse_bare_full_key("4"), None);
        assert_eq!(parse_bare_full_key("Fix a-1"), None);
        assert_eq!(parse_bare_full_key("cadet/CADET-4"), None);
    }

    #[test]
    fn annotate_missing_key_appends_unreadable_projects_only_on_missing_key() {
        let missing: Error = cadet_app::AppError::NoSuchKey("GAM-1".into()).into();
        let annotated = annotate_missing_key(missing, &["gamma".into(), "delta".into()]);
        assert_eq!(
            annotated.to_string(),
            "no task with key GAM-1 (could not read project(s): gamma, delta)"
        );

        let other: Error = "permission denied".into();
        let unchanged = annotate_missing_key(other, &["gamma".into()]);
        assert_eq!(unchanged.to_string(), "permission denied");
    }

    #[test]
    fn a_changes_only_answer_is_incomplete_not_an_empty_project() {
        let project = Project {
            id: "demo".into(),
            path: None,
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        };
        let scan = ChangeSet::Delta {
            upserts: vec![],
            deletes: vec![],
            cursor: cadet_core::Cursor(vec![7]),
        };
        let loaded = live_keys_from_scan(&project, None, scan);
        assert!(loaded.keys.is_empty());
        assert_eq!(
            loaded.incomplete.as_deref(),
            Some("project `demo` answered with only its changes, not a full list of tasks"),
            "{:?}",
            loaded.incomplete
        );
    }
}
