mod api;
#[cfg(feature = "fixture-adapter")]
pub mod check;
#[cfg(feature = "fixture-adapter")]
pub mod fake;
#[cfg(feature = "fixture-adapter")]
pub mod live_write;
mod mirror;
mod projection;
pub mod writes;

use crate::adapter::{
    AccountBinding, AdapterDescriptor, ConnectContext, DiscoveredProject, ListingCompleteness,
    OpenProjectOptions, SourceAdapter, SourceBackend, SourceBinding, SourceConnection,
    SourceDiscovery,
};
use crate::identity::{ProviderTaskId, derive_task_uid, map_provider_tasks};
use crate::{SourceError, credentials};
use api::{ApiError, Client, CommandError, CommandStatus, SyncAnswer};
use cadet_core::{
    Backend, BackendError, Capability, ChangeSet, Cursor, Observed, ProjectConfig, PutOptions,
    Revision, Snapshot, SourceCapabilities, Task, TaskKey, TaskUid, WriteOperation, revision,
};
use cadet_registry::{Registry, SourceConfig};
use cadet_store_sqlite::{
    DiscoveredProjectRecord, DiscoveryRecord, IndexError, ProjectProjection,
    SavedListingCompleteness, SavedProjectStatus, SqliteIndex, StreamCommit, StreamCommitOutcome,
    StreamRecord,
};
use mirror::{Access, Mirror, Status};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use writes::{
    PendingWrite, RetryCheck, RetryDecision, StateUpdate, WriteField, WriteJournal, WriteState,
    encode_labels, evaluate_pending_retry, generate_uuid_v4, item_update_command_json,
    labels_to_send, retry_clock_rejection,
};

pub const TODOIST_SOURCE: &str = "todoist";
pub const TODOIST_URL: &str = "https://api.todoist.com";

const FRESH_MS: i64 = 10_000;
const MAX_WAIT_MS: i64 = 24 * 60 * 60 * 1000;
const COMMIT_ATTEMPTS: usize = 3;
const LOOKUP_OVERLAP_MS: i64 = 60 * 60 * 1000;
const LOOKUP_WINDOW_MS: i64 = 89 * 24 * 60 * 60 * 1000;
const LOOKUP_REQUESTS: usize = 40;

type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;
type Hook = Arc<dyn Fn() + Send + Sync>;

struct Engine {
    endpoint: String,
    fresh_ms: i64,
    now: Clock,
    before_commit: Option<Hook>,
    capabilities: SourceCapabilities,
    before_write_send: Option<Hook>,
    // Which account each token belongs to, asked once per process and never stored.
    accounts: Mutex<BTreeMap<String, String>>,
    // One per account, so a slow one holds up no other.
    pulling: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
}

pub struct TodoistAdapter {
    engine: Arc<Engine>,
}

impl Default for TodoistAdapter {
    fn default() -> Self {
        Self::new(
            TODOIST_URL.into(),
            FRESH_MS,
            Arc::new(|| jiff::Timestamp::now().as_millisecond()),
            None,
            SourceCapabilities::read_only(),
            None,
        )
    }
}

#[cfg(feature = "fixture-adapter")]
pub struct TestOptions {
    pub url: String,
    pub fresh_ms: i64,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub before_commit: Option<Arc<dyn Fn() + Send + Sync>>,
    pub allow_title_write: bool,
    pub before_write_send: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl TodoistAdapter {
    #[cfg(feature = "fixture-adapter")]
    pub fn for_test(options: TestOptions) -> Self {
        Self::for_test_with_description(options, false)
    }

    #[cfg(feature = "fixture-adapter")]
    pub fn for_test_with_description(options: TestOptions, allow_description_write: bool) -> Self {
        let fields = allow_description_write.then_some(WriteField::Description);
        Self::for_test_with_fields(options, fields)
    }

    // `fields` can be written in addition to the title, which `options` decides.
    #[cfg(feature = "fixture-adapter")]
    pub fn for_test_with_fields(
        options: TestOptions,
        fields: impl IntoIterator<Item = WriteField>,
    ) -> Self {
        let fields: Vec<_> = fields.into_iter().collect();
        Self::new(
            options.url,
            options.fresh_ms,
            options.now,
            options.before_commit,
            SourceCapabilities {
                edit_title: options.allow_title_write || fields.contains(&WriteField::Title),
                edit_description: fields.contains(&WriteField::Description),
                edit_priority: fields.contains(&WriteField::Priority),
                edit_tags: fields.contains(&WriteField::Labels),
                ..SourceCapabilities::read_only()
            },
            options.before_write_send,
        )
    }

    fn new(
        endpoint: String,
        fresh_ms: i64,
        now: Clock,
        before_commit: Option<Hook>,
        capabilities: SourceCapabilities,
        before_write_send: Option<Hook>,
    ) -> Self {
        Self {
            engine: Arc::new(Engine {
                endpoint,
                fresh_ms,
                now,
                before_commit,
                capabilities,
                before_write_send,
                accounts: Mutex::default(),
                pulling: Mutex::default(),
            }),
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn index_error(err: IndexError) -> BackendError {
    BackendError::Io(format!("could not use the local index: {err}"))
}

impl SourceAdapter for TodoistAdapter {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            kind: TODOIST_SOURCE.to_string(),
            label: "Todoist".to_string(),
            requires_url: false,
            default_url: Some(self.engine.endpoint.clone()),
            requires_explicit_account: true,
            capabilities: self.engine.capabilities,
        }
    }

    fn validate_config(&self, name: &str, config: &SourceConfig) -> Result<(), SourceError> {
        let endpoint = &self.engine.endpoint;
        if config.url.as_deref() == Some(endpoint) {
            return Ok(());
        }
        Err(SourceError::Config(format!(
            "source `{name}`: `url` must be `{endpoint}` for type `{TODOIST_SOURCE}`"
        )))
    }

    fn connect(
        &self,
        ctx: ConnectContext<'_>,
        warn: &dyn Fn(&str),
    ) -> Result<Arc<dyn SourceConnection>, SourceError> {
        let insecure = credentials::insecure_url_warning(&self.engine.endpoint);
        for warning in ctx.token.warnings.iter().chain(&insecure) {
            warn(warning);
        }
        Ok(Arc::new(TodoistConnection {
            engine: Arc::clone(&self.engine),
            client: Client::new(self.engine.endpoint.clone(), ctx.token.value),
            registry: ctx.registry.clone(),
            source: ctx.source_name.to_string(),
        }))
    }
}

#[derive(Clone)]
struct TodoistConnection {
    engine: Arc<Engine>,
    client: Client,
    registry: Registry,
    source: String,
}

struct Advance {
    mirror: Mirror,
    checkpoint: String,
}

impl TodoistConnection {
    fn now(&self) -> i64 {
        (self.engine.now)()
    }

    fn binding_key(&self, account: &str) -> String {
        SourceBinding {
            source: self.source.clone(),
            provider: TODOIST_SOURCE.to_string(),
            endpoint: self.engine.endpoint.clone(),
            account: AccountBinding::Explicit(account.to_string()),
        }
        .key()
    }

    // The entry in config.toml, once it names the account this binding belongs to.
    fn saved_config(&self) -> Option<&SourceConfig> {
        self.registry.source(&self.source).ok().filter(|config| {
            config.kind == TODOIST_SOURCE
                && config.endpoint() == self.engine.endpoint
                && config.account.is_some()
        })
    }

    fn index(&self) -> Result<SqliteIndex, BackendError> {
        SqliteIndex::open(&self.registry.index_path()).map_err(index_error)
    }

    fn ask_tracked_gated<T>(
        &self,
        pre_send: impl FnOnce() -> Result<(), BackendError>,
        request: impl FnOnce(&Client) -> Result<T, ApiError>,
    ) -> Result<T, (ApiError, bool)> {
        let known = locked(&self.engine.accounts)
            .get(self.client.token())
            .cloned();
        let account = known.or_else(|| self.saved_config()?.account.clone());
        let Some(key) = account.map(|account| self.binding_key(&account)) else {
            pre_send().map_err(|err| (ApiError::from(err), false))?;
            return request(&self.client).map_err(|err| (err, true));
        };
        let index = self.index().map_err(|err| (ApiError::from(err), false))?;
        let now = self.now();
        let left = index
            .source_wait(&key)
            .map_err(|err| (ApiError::from(index_error(err)), false))?
            .map(|until| until - now)
            .filter(|left| (1..=MAX_WAIT_MS).contains(left));
        if let Some(left) = left {
            return Err((
                BackendError::RateLimited {
                    reason: format!(
                        "Todoist asked to wait another {} seconds",
                        (left + 999) / 1000
                    ),
                    retry_after_ms: Some(left as u64),
                }
                .into(),
                false,
            ));
        }
        pre_send().map_err(|err| (ApiError::from(err), false))?;
        let answer = request(&self.client);
        if let Err(ApiError {
            wait_ms: Some(wait_ms),
            ..
        }) = &answer
        {
            let wait_ms = i64::try_from(*wait_ms).map_or(MAX_WAIT_MS, |ms| ms.min(MAX_WAIT_MS));
            let now = self.now();
            index
                .extend_source_wait(&key, now + wait_ms, now + MAX_WAIT_MS)
                .map_err(|err| (ApiError::from(index_error(err)), true))?;
        }
        answer.map_err(|err| (err, true))
    }

    // Runs one request, or none while Todoist still asks to be left alone.
    fn ask<T>(&self, request: impl FnOnce(&Client) -> Result<T, ApiError>) -> Result<T, ApiError> {
        self.ask_tracked_gated(|| Ok(()), request)
            .map_err(|(err, _)| err)
    }

    fn account(&self) -> Result<String, BackendError> {
        if let Some(account) = locked(&self.engine.accounts).get(self.client.token()) {
            return Ok(account.clone());
        }
        let account = self.fetch_live_account()?;
        locked(&self.engine.accounts).insert(self.client.token().to_string(), account.clone());
        Ok(account)
    }

    fn fetch_live_account(&self) -> Result<String, BackendError> {
        let account = self.ask(Client::user_id).map_err(|err| err.error)?;
        AccountBinding::parse_explicit(&account)
            .ok()
            .and_then(|binding| binding.as_id().map(str::to_string))
            .ok_or_else(|| BackendError::Refused("Todoist reported no usable account id".into()))
    }

    fn verify_live_account(&self, expected: &str) -> Result<(), BackendError> {
        let live = self.fetch_live_account()?;
        if live != expected {
            return Err(BackendError::Refused(format!(
                "Todoist answered for account `{live}` instead of `{expected}`"
            )));
        }
        Ok(())
    }

    fn check_rate_limit(&self, account: &str) -> Result<(), BackendError> {
        let key = self.binding_key(account);
        let index = self.index()?;
        let now = self.now();
        let left = index
            .source_wait(&key)
            .map_err(index_error)?
            .map(|until| until - now)
            .filter(|left| (1..=MAX_WAIT_MS).contains(left));
        if let Some(left) = left {
            return Err(BackendError::RateLimited {
                reason: format!(
                    "Todoist asked to wait another {} seconds",
                    (left + 999) / 1000
                ),
                retry_after_ms: Some(left as u64),
            });
        }
        Ok(())
    }

    fn check_owner(&self, account: &str, answer: &SyncAnswer) -> Result<(), BackendError> {
        match &answer.user {
            Some(user) if user.id == account => Ok(()),
            Some(user) => Err(BackendError::Refused(format!(
                "Todoist answered for account `{}` instead of `{account}`",
                user.id
            ))),
            None if answer.full_sync => Err(BackendError::Refused(
                "Todoist did not say which account its full answer belongs to".into(),
            )),
            None => Ok(()),
        }
    }

    fn sync(&self, account: &str, checkpoint: Option<&str>) -> Result<SyncAnswer, ApiError> {
        let answer = self.ask(|client| client.sync(checkpoint))?;
        self.check_owner(account, &answer)?;
        if checkpoint.is_none() && !answer.full_sync {
            return Err(BackendError::Io(
                "Todoist answered a request for everything with changes only".into(),
            )
            .into());
        }
        Ok(answer)
    }

    fn advance(
        &self,
        account: &str,
        before: &Mirror,
        checkpoint: Option<&str>,
        synced_ms: Option<i64>,
    ) -> Result<Advance, BackendError> {
        let last_sync = synced_ms.and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok());
        let answer = match self.sync(account, checkpoint) {
            Err(err) if err.stale_checkpoint && checkpoint.is_some() => self.sync(account, None),
            answer => answer,
        }
        .map_err(|err| err.error)?;
        let mut next = before.apply(&answer, account, last_sync)?;
        let mut checkpoint = answer.sync_token;
        if answer.full_sync {
            // A full answer may be older than the account; the changes since then follow at once.
            let changes = self
                .sync(account, Some(&checkpoint))
                .map_err(|err| err.error)?;
            next = next.apply(&changes, account, last_sync)?;
            checkpoint = changes.sync_token;
            if let Some(synced_ms) = synced_ms {
                self.find_completed(before, &mut next, synced_ms)?;
            }
        }
        Ok(Advance {
            mirror: next,
            checkpoint,
        })
    }

    // Looks only for tasks Cadet already had, among those completed since the last good sync.
    fn find_completed(
        &self,
        before: &Mirror,
        next: &mut Mirror,
        synced_ms: i64,
    ) -> Result<(), BackendError> {
        let mut wanted = before.newly_unlisted(next);
        let now = self.now();
        let mut since = synced_ms.saturating_sub(LOOKUP_OVERLAP_MS);
        let mut cursor: Option<String> = None;
        for _ in 0..LOOKUP_REQUESTS {
            if wanted.is_empty() || since >= now {
                break;
            }
            let until = since.saturating_add(LOOKUP_WINDOW_MS).min(now);
            let (from, to) = (utc_second(since)?, utc_second(until)?);
            let page = match self.ask(|client| client.completed(&from, &to, cursor.as_deref())) {
                // The lookup only explains why a task is missing; the refresh is good without it.
                Err(err) if err.is_refusal => return Ok(()),
                page => page.map_err(|err| err.error)?,
            };
            for item in page.items.iter().filter(|item| wanted.remove(&item.id)) {
                next.complete(item);
            }
            cursor = page.next_cursor.filter(|cursor| !cursor.is_empty());
            if cursor.is_none() {
                since = until;
            }
        }
        Ok(())
    }

    // Whether config.toml still has this source for this account.
    fn is_configured(&self, account: &str) -> bool {
        Registry::load_from(self.registry.root.clone()).is_ok_and(|reg| {
            reg.source(&self.source).is_ok_and(|config| {
                config.kind == TODOIST_SOURCE
                    && config.endpoint() == self.engine.endpoint
                    && config.account.as_deref() == Some(account)
            })
        })
    }

    // With `only`, a copy that is recent enough is reused and just that project is made sure of.
    fn pull(&self, account: &str, only: Option<&str>) -> Result<Mirror, BackendError> {
        self.pull_with_freshness(account, only, false)
            .map(|(mirror, _)| mirror)
    }

    fn pull_fresh(&self, account: &str) -> Result<(Mirror, i64), BackendError> {
        self.pull_with_freshness(account, None, true)
    }

    fn pull_with_freshness(
        &self,
        account: &str,
        only: Option<&str>,
        force_fresh: bool,
    ) -> Result<(Mirror, i64), BackendError> {
        let key = self.binding_key(account);
        let pulling = Arc::clone(locked(&self.engine.pulling).entry(key.clone()).or_default());
        let _one_at_a_time = locked(&pulling);
        let changed = || {
            BackendError::Unavailable(format!(
                "source `{}` was changed or removed meanwhile — try again",
                self.source
            ))
        };
        let index = self.index()?;
        let mut had_stream = false;
        for _ in 0..COMMIT_ATTEMPTS {
            let stream = index.source_stream(&self.source).map_err(index_error)?;
            let seen = stream.as_ref().map(|stream| stream.generation.clone());
            let own = stream.filter(|stream| stream.binding == key);
            // A removal empties the index before it takes the source out of config.toml.
            if had_stream && own.is_none() {
                return Err(changed());
            }
            had_stream = seen.is_some();
            let old = own
                .as_ref()
                .map(|stream| stream.records.as_slice())
                .unwrap_or_default();
            let (before, is_complete) = Mirror::from_records(old);
            let saved_ms = own.as_ref().map(|stream| stream.synced_ms);
            let checkpoint = own
                .as_ref()
                .filter(|_| is_complete)
                .and_then(|stream| stream.checkpoint.as_deref())
                .and_then(|checkpoint| std::str::from_utf8(checkpoint).ok());
            let now = self.now();
            let recent = checkpoint.zip(saved_ms).filter(|(_, saved_ms)| {
                !force_fresh
                    && only.is_some()
                    && (0..self.engine.fresh_ms).contains(&(now - saved_ms))
            });
            let (advance, synced_ms, only, moved_into) = match recent {
                Some((checkpoint, saved_ms)) => {
                    let unchanged = Advance {
                        mirror: before,
                        checkpoint: checkpoint.to_string(),
                    };
                    (unchanged, saved_ms, only, BTreeSet::new())
                }
                None => {
                    let advance = self.advance(account, &before, checkpoint, saved_ms)?;
                    let moved_into = before.moved_into(&advance.mirror);
                    (advance, now, None, moved_into)
                }
            };
            let (projections, confirmed) =
                self.projections(&index, account, &key, &advance.mirror, only, &moved_into)?;
            if recent.is_some() && projections.is_empty() {
                return Ok((advance.mirror, synced_ms));
            }
            let new = advance.mirror.to_records()?;
            let (upserts, deletes) = record_changes(old, &new);
            let caps = self.engine.capabilities;
            let listed: Vec<_> = discovered(&advance.mirror, caps)
                .iter()
                .map(listing_record)
                .collect();
            if let Some(before_commit) = &self.engine.before_commit {
                before_commit();
            }
            let outcome = index
                .commit_source_stream(StreamCommit {
                    binding: &key,
                    seen: seen.as_deref(),
                    checkpoint: advance.checkpoint.as_bytes(),
                    upserts: &upserts,
                    deletes: &deletes,
                    listing: DiscoveryRecord {
                        source: &self.source,
                        provider: TODOIST_SOURCE,
                        url: &self.engine.endpoint,
                        account_id: Some(account),
                        server_version: None,
                        capabilities: caps,
                        completeness: SavedListingCompleteness::Complete,
                        checkpoint: None,
                        projects: &listed,
                        now_ms: synced_ms,
                    },
                    projections: &projections,
                    confirmed: &confirmed,
                    is_wanted: &|| self.is_configured(account),
                })
                .map_err(index_error)?;
            match outcome {
                StreamCommitOutcome::Committed => return Ok((advance.mirror, synced_ms)),
                StreamCommitOutcome::Unwanted => return Err(changed()),
                StreamCommitOutcome::Superseded => {}
            }
        }
        Err(BackendError::Unavailable(
            "other Cadet processes kept refreshing this source at the same time — try again".into(),
        ))
    }

    // The projects whose rows have to be written, and the ones that already are as they should be.
    fn projections(
        &self,
        index: &SqliteIndex,
        account: &str,
        key: &str,
        mirror: &Mirror,
        only: Option<&str>,
        moved_into: &BTreeSet<String>,
    ) -> Result<(Vec<ProjectProjection>, Vec<String>), BackendError> {
        let mut changed = Vec::new();
        let mut confirmed = Vec::new();
        let offered = mirror
            .projects
            .iter()
            .map(|(id, project)| (id.as_str(), project.access == Access::Listed))
            .filter(|(id, _)| only.is_none_or(|only| only == *id))
            .filter(|(id, _)| {
                self.registry
                    .source(&self.source)
                    .is_ok_and(|config| config.offers(id))
            });
        for (id, is_served) in offered {
            let project = self
                .registry
                .source_project(&self.source, id)
                .map_err(BackendError::Io)?;
            if self.registry.find(&project.id).is_some() {
                continue;
            }
            let location = self.registry.project_location(&project);
            let is_bound = index
                .is_bound_to(&project.id, &location)
                .map_err(index_error)?;
            // An archived project Cadet never showed only matters once a shown task moves there.
            if !is_served && !is_bound && !moved_into.contains(id) {
                continue;
            }
            let (config_toml, tasks) = self.rows(account, key, mirror, id)?;
            let cursor = projection::fingerprint(&config_toml, &tasks);
            let saved = index.cursor(&project.id).map_err(index_error)?;
            if is_bound && saved.as_ref() == Some(&cursor) {
                if is_served {
                    confirmed.push(project.id);
                }
                continue;
            }
            changed.push(ProjectProjection {
                project: project.id,
                location,
                store_id: Some(key.to_string()),
                config_toml,
                tasks,
                cursor,
                is_served,
            });
        }
        Ok((changed, confirmed))
    }

    fn rows(
        &self,
        account: &str,
        key: &str,
        mirror: &Mirror,
        id: &str,
    ) -> Result<(String, Vec<Task>), BackendError> {
        let config = projection::project_config(mirror, id).ok_or(BackendError::NotFound)?;
        let tasks = map_provider_tasks(
            Some(&self.registry.index_path()),
            key,
            id,
            &config.prefix,
            projection::project_tasks(mirror, id, account)?,
        )?;
        Ok((config.render_toml(), tasks))
    }

    fn source_error(&self, err: &BackendError) -> SourceError {
        match err {
            BackendError::Refused(reason) => {
                SourceError::AccountMismatch(format!("source `{}`: {reason}", self.source))
            }
            err => SourceError::from_backend(&self.source, err),
        }
    }

    // A source that is only being tried out leaves no projects or tasks in the index.
    fn preview(&self, account: &str) -> Result<Mirror, BackendError> {
        let answer = self.ask(Client::list_projects).map_err(|err| err.error)?;
        self.check_owner(account, &answer)?;
        Mirror::default().apply(&answer, account, None)
    }
}

fn utc_second(ms: i64) -> Result<String, BackendError> {
    jiff::Timestamp::from_second(ms.div_euclid(1000))
        .map(|at| at.to_string())
        .map_err(|err| BackendError::Io(err.to_string()))
}

fn record_changes(
    old: &[StreamRecord],
    new: &[StreamRecord],
) -> (Vec<StreamRecord>, Vec<(String, String)>) {
    let key = |record: &StreamRecord| (record.kind.clone(), record.provider_id.clone());
    let before: BTreeMap<_, _> = old.iter().map(|record| (key(record), record)).collect();
    let after: BTreeSet<_> = new.iter().map(key).collect();
    let upserts = new
        .iter()
        .filter(|record| before.get(&key(record)) != Some(record))
        .cloned()
        .collect();
    let deletes = before
        .into_keys()
        .filter(|key| !after.contains(key))
        .collect();
    (upserts, deletes)
}

fn discovered(mirror: &Mirror, capabilities: SourceCapabilities) -> Vec<DiscoveredProject> {
    mirror
        .projects
        .iter()
        .map(|(id, project)| DiscoveredProject {
            id: id.clone(),
            provider_id: id.clone(),
            display_name: Some(project.name.clone()),
            storage: None,
            access: project.access.into(),
            capabilities,
        })
        .collect()
}

fn listing_record(project: &DiscoveredProject) -> DiscoveredProjectRecord {
    DiscoveredProjectRecord {
        id: project.id.clone(),
        storage: None,
        status: SavedProjectStatus::from(project.access),
        provider_id: Some(project.provider_id.clone()),
        display_name: project.display_name.clone(),
        capabilities: project.capabilities,
    }
}

impl SourceConnection for TodoistConnection {
    fn kind(&self) -> &str {
        TODOIST_SOURCE
    }

    fn endpoint(&self) -> &str {
        &self.engine.endpoint
    }

    fn capabilities(&self) -> SourceCapabilities {
        self.engine.capabilities
    }

    fn account_id(&self) -> Result<Option<String>, SourceError> {
        self.account()
            .map(Some)
            .map_err(|err| self.source_error(&err))
    }

    fn discover(&self, _checkpoint: Option<&[u8]>) -> Result<SourceDiscovery, SourceError> {
        let account = self.account().map_err(|err| self.source_error(&err))?;
        let configured = self
            .saved_config()
            .and_then(|config| config.account.as_deref());
        let is_stored = configured == Some(account.as_str());
        let mirror = if is_stored {
            self.pull(&account, None)
        } else {
            self.preview(&account)
        }
        .map_err(|err| self.source_error(&err))?;
        let caps = self.engine.capabilities;
        Ok(SourceDiscovery {
            projects: discovered(&mirror, caps),
            account: Some(account),
            server_version: None,
            completeness: ListingCompleteness::Complete,
            checkpoint: None,
            capabilities: caps,
            is_stored,
        })
    }

    fn open_project(
        &self,
        project_id: &str,
        options: OpenProjectOptions,
    ) -> Result<Box<dyn SourceBackend>, SourceError> {
        let account = self.account().map_err(|err| self.source_error(&err))?;
        Ok(Box::new(TodoistProject {
            key: options
                .source_binding_key
                .unwrap_or_else(|| self.binding_key(&account)),
            conn: self.clone(),
            account,
            project_id: project_id.to_string(),
        }))
    }
}

#[derive(Clone)]
struct TodoistProject {
    conn: TodoistConnection,
    account: String,
    key: String,
    project_id: String,
}

impl TodoistProject {
    fn unsupported(capability: &str) -> BackendError {
        BackendError::Unsupported {
            capability: capability.to_string(),
        }
    }

    fn check_listed(&self, mirror: &Mirror) -> Result<(), BackendError> {
        match mirror.projects.get(&self.project_id) {
            Some(project) => match project.access {
                Access::Listed => Ok(()),
                Access::Unlisted => Err(BackendError::ProjectUnavailable(format!(
                    "Todoist does not list project `{}` now — it may be archived",
                    project.name
                ))),
                Access::Lost => Err(BackendError::AccessLost(
                    "this account left the shared project".into(),
                )),
                Access::Deleted => Err(BackendError::ProjectDeleted(
                    "Todoist reported it as deleted".into(),
                )),
            },
            None => Err(BackendError::NotFound),
        }
    }

    fn pull(&self) -> Result<Mirror, BackendError> {
        let mirror = self.conn.pull(&self.account, Some(&self.project_id))?;
        self.check_listed(&mirror)?;
        Ok(mirror)
    }

    fn pull_fresh_verified(&self) -> Result<(Mirror, i64), BackendError> {
        if !self.conn.is_configured(&self.account) {
            return Err(BackendError::Unavailable(format!(
                "source `{}` was changed or removed meanwhile — try again",
                self.conn.source
            )));
        }
        self.conn.verify_live_account(&self.account)?;
        let (mirror, synced_ms) = self.conn.pull_fresh(&self.account)?;
        self.check_listed(&mirror)?;
        Ok((mirror, synced_ms))
    }

    fn live_task_in_mirror(
        &self,
        mirror: &Mirror,
        uid: &TaskUid,
    ) -> Result<Option<(String, mirror::Task, Task)>, BackendError> {
        let Some((provider_id, mirror_task)) = mirror.tasks.iter().find(|(id, item)| {
            item.project == self.project_id
                && derive_task_uid(&self.key, &ProviderTaskId::account_wide(*id)) == *uid
        }) else {
            return Ok(None);
        };
        let (_, tasks) = self
            .conn
            .rows(&self.account, &self.key, mirror, &self.project_id)?;
        let Some(projected) = tasks.into_iter().find(|item| item.uid == *uid) else {
            return Ok(None);
        };
        Ok(Some((provider_id.clone(), mirror_task.clone(), projected)))
    }

    fn rows(&self) -> Result<(ProjectConfig, Vec<Task>), BackendError> {
        let mirror = self.pull()?;
        let config =
            projection::project_config(&mirror, &self.project_id).ok_or(BackendError::NotFound)?;
        let (_, tasks) = self
            .conn
            .rows(&self.account, &self.key, &mirror, &self.project_id)?;
        Ok((config, tasks))
    }
}

fn field_capability(field: WriteField) -> Capability {
    match field {
        WriteField::Title => Capability::EditTitle,
        WriteField::Description => Capability::EditDescription,
        WriteField::Priority => Capability::EditPriority,
        WriteField::Labels => Capability::EditTags,
    }
}

fn task_field_value(task: &Task, field: WriteField) -> Cow<'_, str> {
    match field {
        WriteField::Title => task.title.as_str().into(),
        WriteField::Description => task.body.as_str().into(),
        WriteField::Priority => task.priority.as_str().into(),
        WriteField::Labels => encode_labels(&task.tags).into(),
    }
}

fn value_to_send<'a>(live: &Task, edited: &'a Task, field: WriteField) -> Cow<'a, str> {
    match field {
        WriteField::Labels => encode_labels(&labels_to_send(&live.tags, &edited.tags)).into(),
        _ => task_field_value(edited, field),
    }
}

fn check_known_priority(field: WriteField, task: &mirror::Task) -> Result<(), BackendError> {
    if field == WriteField::Priority && projection::priority_name(task.priority).is_none() {
        return Err(BackendError::Refused(format!(
            "Todoist reports priority {}, which Cadet does not know; change it in Todoist first",
            task.priority
        )));
    }
    Ok(())
}

fn requested_field(set: &BTreeSet<String>) -> Result<Option<WriteField>, BackendError> {
    if set.is_empty() {
        return Ok(None);
    }
    if set.len() != 1 {
        return Err(TodoistProject::unsupported(Capability::Edit.label()));
    }
    match set.iter().next().map(String::as_str) {
        Some("title") => Ok(Some(WriteField::Title)),
        Some("body") => Ok(Some(WriteField::Description)),
        Some("priority") => Ok(Some(WriteField::Priority)),
        Some("tags") => Ok(Some(WriteField::Labels)),
        _ => Err(TodoistProject::unsupported(Capability::Edit.label())),
    }
}

fn other_fields_unchanged(before: &Task, after: &Task) -> bool {
    before.uid == after.uid
        && before.state == after.state
        && before.due == after.due
        && before.parent == after.parent
        && before.depends_on == after.depends_on
        && before.fields == after.fields
}

fn expected_field_value(options: &PutOptions, field: WriteField) -> Option<Cow<'_, str>> {
    match field {
        WriteField::Title => options.expected_title.as_deref().map(Cow::from),
        WriteField::Description => options.expected_body.as_deref().map(Cow::from),
        WriteField::Priority => options
            .expected_priority
            .as_ref()
            .map(|priority| priority.as_str().into()),
        WriteField::Labels => options
            .expected_tags
            .as_deref()
            .map(|tags| encode_labels(tags).into()),
    }
}

// A revision ignores spaces at the end of a line, so these need the exact value too.
fn is_missing_exact_value(field: WriteField, expected: Option<&str>) -> bool {
    matches!(field, WriteField::Description | WriteField::Labels) && expected.is_none()
}

fn only_requested_field_may_differ(live: &Task, edited: &Task, req: WriteField) -> bool {
    let mut untouched = edited.clone();
    match req {
        WriteField::Title => untouched.title.clone_from(&live.title),
        WriteField::Description => untouched.body.clone_from(&live.body),
        WriteField::Priority => untouched.priority.clone_from(&live.priority),
        WriteField::Labels => untouched.tags.clone_from(&live.tags),
    }
    revision(&untouched) == revision(live)
}

fn inferred_field(before: &Task, after: &Task) -> Result<Option<WriteField>, BackendError> {
    let mut changed = WriteField::ALL.into_iter().filter(|field| {
        !field.is_same(
            &task_field_value(before, *field),
            &task_field_value(after, *field),
        )
    });
    match (changed.next(), changed.next()) {
        (field, None) if other_fields_unchanged(before, after) => Ok(field),
        _ => Err(TodoistProject::unsupported(Capability::Edit.label())),
    }
}

fn format_command_error(field: WriteField, err: &CommandError) -> String {
    let code = match (err.http_code, err.error_code) {
        (Some(http), Some(code)) => format!("HTTP {http}, code {code}"),
        (Some(http), None) => format!("HTTP {http}"),
        (None, Some(code)) => format!("code {code}"),
        (None, None) => "error".into(),
    };
    let detail = err
        .error
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .or(err.error_tag.as_deref())
        .unwrap_or("Todoist rejected the command");
    format!("Todoist rejected {} edit ({code}): {detail}", field.label())
}

impl SourceBackend for TodoistProject {
    fn source_capabilities(&self) -> SourceCapabilities {
        self.conn.engine.capabilities
    }

    fn with_command(self: Box<Self>, _command: TaskUid) -> Box<dyn SourceBackend> {
        self
    }

    fn with_queued_errors(self: Box<Self>) -> Box<dyn SourceBackend> {
        self
    }

    fn with_cached_read_timeout(self: Box<Self>) -> Box<dyn SourceBackend> {
        self
    }

    fn clone_backend(&self) -> Option<Box<dyn SourceBackend>> {
        Some(Box::new(self.clone()))
    }

    fn connection(&self) -> Option<Arc<dyn SourceConnection>> {
        Some(Arc::new(self.conn.clone()))
    }

    fn into_backend(self: Box<Self>) -> Box<dyn Backend> {
        self
    }
}

impl Backend for TodoistProject {
    fn capabilities(&self) -> SourceCapabilities {
        self.conn.engine.capabilities
    }

    fn load_project(&self) -> Result<ProjectConfig, BackendError> {
        let saved = self
            .conn
            .index()?
            .source_stream(&self.conn.source)
            .map_err(index_error)?
            .filter(|stream| stream.binding == self.key)
            .and_then(|stream| {
                let (mirror, _) = Mirror::from_records(&stream.records);
                projection::project_config(&mirror, &self.project_id)
            });
        match saved {
            Some(config) => Ok(config),
            None => Ok(self.rows()?.0),
        }
    }

    fn save_project(&self, _cfg: ProjectConfig) -> Result<(), BackendError> {
        Err(Self::unsupported("updating project configuration"))
    }

    fn get(&self, uid: TaskUid) -> Result<Option<Task>, BackendError> {
        Ok(self.rows()?.1.into_iter().find(|task| task.uid == uid))
    }

    fn put(
        &self,
        task: Task,
        expected: Option<Revision>,
        options: PutOptions,
    ) -> Result<Revision, BackendError> {
        let caps = self.capabilities();
        if !WriteField::ALL
            .into_iter()
            .any(|field| caps.supports(field_capability(field)))
        {
            return Err(Self::unsupported("writing tasks"));
        }
        if options.create_new
            || options.transfer_from.is_some()
            || !matches!(options.operation, WriteOperation::Edit)
        {
            return Err(Self::unsupported(Capability::Edit.label()));
        }
        let requested = requested_field(&options.set)?;
        if let Some(field) = requested {
            let needed = field_capability(field);
            if !caps.supports(needed) {
                return Err(Self::unsupported(needed.label()));
            }
            if expected_field_value(&options, field).is_none() {
                return Err(Self::unsupported(
                    "Todoist edits without the expected current value",
                ));
            }
        }
        let Some(expected_rev) = expected else {
            return Err(Self::unsupported("unconditional Todoist writes"));
        };
        if !self.conn.is_configured(&self.account) {
            return Err(BackendError::Unavailable(format!(
                "source `{}` was changed or removed meanwhile — try again",
                self.conn.source
            )));
        }

        let mut journal = WriteJournal::open(&self.conn.registry.root)?;
        let _task_lock = journal.try_lock_task(&self.key, &task.uid)?;
        let existing = journal.get(&self.key, &task.uid)?;

        let (mirror, live_synced_ms) = self.pull_fresh_verified()?;
        let found = self.live_task_in_mirror(&mirror, &task.uid)?;

        struct SendPlan {
            field: WriteField,
            uuid: String,
            command_json: String,
            earliest_send_ms: i64,
            observed_ms: i64,
            live_value: String,
            live_revision: String,
            was_retry: bool,
        }

        let plan = match existing {
            Some(pending) => {
                let check_now = self.conn.now();
                let observed_check = (check_now > 0).then_some(check_now.max(live_synced_ms));
                let Some((provider_id, mirror_task, live_task)) = found else {
                    let reason = "Todoist task is no longer in this project after an uncertain write; reconcile before writing";
                    journal.mark_state(
                        &self.key,
                        &task.uid,
                        &pending.uuid,
                        StateUpdate {
                            state: WriteState::NeedsReconciliation,
                            reason: Some(reason),
                            observed_value: None,
                            observed_revision: None,
                            observed_time_ms: observed_check,
                        },
                    )?;
                    return Err(BackendError::WriteUncertain(reason.into()));
                };
                if mirror_task.status != Status::Active {
                    let reason = "Todoist task is no longer active after an uncertain write; reconcile before writing";
                    let live_rev = revision(&live_task);
                    journal.mark_state(
                        &self.key,
                        &task.uid,
                        &pending.uuid,
                        StateUpdate {
                            state: WriteState::NeedsReconciliation,
                            reason: Some(reason),
                            observed_value: Some(&task_field_value(&live_task, pending.field)),
                            observed_revision: Some(live_rev.as_str()),
                            observed_time_ms: observed_check,
                        },
                    )?;
                    return Err(BackendError::WriteUncertain(reason.into()));
                }
                let live_rev = revision(&live_task);
                let field = match requested {
                    Some(req) => req,
                    None if live_rev.as_str() == pending.base_revision => {
                        match inferred_field(&live_task, &task)? {
                            Some(inf) => inf,
                            None => pending.field,
                        }
                    }
                    None => pending.field,
                };
                let needed = field_capability(field);
                if !caps.supports(needed) {
                    return Err(Self::unsupported(needed.label()));
                }
                check_known_priority(field, &mirror_task)?;
                let desired_value = task_field_value(&task, field);
                field.api_value(&desired_value)?;
                let live_value = task_field_value(&live_task, pending.field);
                match evaluate_pending_retry(
                    &pending,
                    &RetryCheck {
                        binding_key: &self.key,
                        account_id: &self.account,
                        source: &self.conn.source,
                        project_id: &self.project_id,
                        provider_task_id: &provider_id,
                        desired_field: field,
                        desired_value: &desired_value,
                        live_value: &live_value,
                        live_revision: &live_rev,
                        now_ms: check_now,
                        live_synced_ms,
                    },
                ) {
                    RetryDecision::Replay => {
                        let expected_value = expected_field_value(&options, field);
                        if live_rev != expected_rev
                            || expected_value
                                .as_deref()
                                .is_some_and(|expected| !field.is_same(expected, &live_value))
                        {
                            return Err(BackendError::RevisionMismatch);
                        }
                        if is_missing_exact_value(field, expected_value.as_deref()) {
                            return Err(Self::unsupported(
                                "Todoist edits without the expected current value",
                            ));
                        }
                        let allowed = match requested {
                            Some(req) => only_requested_field_may_differ(&live_task, &task, req),
                            None => {
                                inferred_field(&live_task, &task)?.is_none_or(|inf| inf == field)
                            }
                        };
                        if !allowed {
                            return Err(Self::unsupported(Capability::Edit.label()));
                        }
                        self.conn.check_rate_limit(&self.account)?;
                        let observed_ms = pending.last_synced_ms.max(check_now).max(live_synced_ms);
                        journal.record_observed_time(
                            &self.key,
                            &task.uid,
                            &pending.uuid,
                            observed_ms,
                        )?;
                        SendPlan {
                            field,
                            uuid: pending.uuid,
                            command_json: pending.command_json,
                            earliest_send_ms: pending.earliest_send_ms,
                            observed_ms,
                            live_value: live_value.to_string(),
                            live_revision: live_rev.as_str().to_string(),
                            was_retry: true,
                        }
                    }
                    RetryDecision::DifferentField { reason } => {
                        if let Some(observed_ms) = observed_check {
                            journal.record_observed_time(
                                &self.key,
                                &task.uid,
                                &pending.uuid,
                                observed_ms,
                            )?;
                        }
                        return Err(BackendError::WriteUncertain(reason));
                    }
                    RetryDecision::NeedsReconciliation {
                        reason,
                        observed_value,
                        observed_revision,
                    } => {
                        journal.mark_state(
                            &self.key,
                            &task.uid,
                            &pending.uuid,
                            StateUpdate {
                                state: WriteState::NeedsReconciliation,
                                reason: Some(&reason),
                                observed_value: observed_value.as_deref(),
                                observed_revision: observed_revision.as_deref(),
                                observed_time_ms: observed_check,
                            },
                        )?;
                        return Err(BackendError::WriteUncertain(reason));
                    }
                }
            }
            None => {
                let Some((provider_id, mirror_task, live_task)) = found else {
                    return Err(BackendError::NotFound);
                };
                let live_rev = revision(&live_task);
                if live_rev != expected_rev {
                    return Err(BackendError::RevisionMismatch);
                }
                let field = match requested {
                    Some(req) => {
                        if !only_requested_field_may_differ(&live_task, &task, req) {
                            return Err(Self::unsupported(Capability::Edit.label()));
                        }
                        req
                    }
                    None => {
                        if options
                            .expected_title
                            .as_deref()
                            .is_some_and(|expected| expected != live_task.title)
                            || options
                                .expected_body
                                .as_deref()
                                .is_some_and(|expected| expected != live_task.body)
                        {
                            return Err(BackendError::RevisionMismatch);
                        }
                        match inferred_field(&live_task, &task)? {
                            Some(inf) => inf,
                            None => return Ok(live_rev),
                        }
                    }
                };
                let needed = field_capability(field);
                if !caps.supports(needed) {
                    return Err(Self::unsupported(needed.label()));
                }
                if mirror_task.status != Status::Active {
                    return Err(BackendError::Refused(format!(
                        "only active Todoist tasks can have their {} edited",
                        field.label()
                    )));
                }
                check_known_priority(field, &mirror_task)?;
                let live_value = task_field_value(&live_task, field);
                let expected_value = expected_field_value(&options, field);
                if is_missing_exact_value(field, expected_value.as_deref()) {
                    return Err(Self::unsupported(
                        "Todoist edits without the expected current value",
                    ));
                }
                if expected_value
                    .as_deref()
                    .is_some_and(|expected| !field.is_same(expected, &live_value))
                {
                    return Err(BackendError::RevisionMismatch);
                }
                let desired_value = value_to_send(&live_task, &task, field);
                if field.is_same(&desired_value, &live_value) {
                    return Ok(live_rev);
                }
                self.conn.check_rate_limit(&self.account)?;
                let now = self.conn.now();
                if now <= 0 || (live_synced_ms > 0 && now < live_synced_ms) {
                    return Err(BackendError::WriteUnsent(
                        "system clock is invalid or moved backward; refusing Todoist write".into(),
                    ));
                }
                let observed_ms = live_synced_ms.max(now);
                let uuid = generate_uuid_v4();
                let command_json =
                    item_update_command_json(field, &uuid, &provider_id, &desired_value)?;
                let pending = PendingWrite {
                    binding_key: self.key.clone(),
                    task_uid: task.uid.as_str().to_string(),
                    account_id: self.account.clone(),
                    source: self.conn.source.clone(),
                    project_id: self.project_id.clone(),
                    provider_task_id: provider_id,
                    uuid: uuid.clone(),
                    field,
                    base_value: live_value.to_string(),
                    base_revision: live_rev.as_str().to_string(),
                    target_value: desired_value.to_string(),
                    command_json: command_json.clone(),
                    earliest_send_ms: now,
                    last_synced_ms: observed_ms,
                    state: WriteState::InFlight,
                    reason: None,
                    observed_value: None,
                    observed_revision: None,
                };
                journal.insert_in_flight(&pending)?;
                SendPlan {
                    field,
                    uuid,
                    command_json,
                    earliest_send_ms: now,
                    observed_ms,
                    live_value: live_value.to_string(),
                    live_revision: live_rev.as_str().to_string(),
                    was_retry: false,
                }
            }
        };

        if let Some(before_write_send) = &self.conn.engine.before_write_send {
            before_write_send();
        }

        let send_result = self.conn.ask_tracked_gated(
            || {
                let send_now = self.conn.now();
                if plan.was_retry {
                    if let Some(reason) = retry_clock_rejection(
                        plan.earliest_send_ms,
                        plan.observed_ms,
                        live_synced_ms,
                        send_now,
                    ) {
                        journal.mark_state(
                            &self.key,
                            &task.uid,
                            &plan.uuid,
                            StateUpdate {
                                state: WriteState::NeedsReconciliation,
                                reason: Some(reason),
                                observed_value: Some(&plan.live_value),
                                observed_revision: Some(&plan.live_revision),
                                observed_time_ms: (send_now > 0).then_some(send_now),
                            },
                        )?;
                        return Err(BackendError::WriteUncertain(reason.into()));
                    }
                    journal.record_retry_send(&self.key, &task.uid, &plan.uuid, send_now)?;
                } else {
                    if send_now <= 0
                        || send_now < plan.earliest_send_ms
                        || send_now < plan.observed_ms
                        || (live_synced_ms > 0 && send_now < live_synced_ms)
                    {
                        return Err(BackendError::WriteUnsent(
                            "system clock is invalid or moved backward; refusing Todoist write"
                                .into(),
                        ));
                    }
                    if send_now > plan.observed_ms {
                        journal.record_observed_time(&self.key, &task.uid, &plan.uuid, send_now)?;
                    }
                }
                Ok(())
            },
            |client| client.send_commands(&plan.command_json),
        );

        let post_observed = || {
            let now = self.conn.now();
            (now > 0).then_some(now)
        };
        let label = plan.field.label();

        match send_result {
            Ok(answer) => match answer.sync_status.get(&plan.uuid) {
                Some(status) if status.is_ok() => {
                    journal.resolve_and_scrub(&self.key, &task.uid, &plan.uuid)?;
                    if let Ok((refreshed_mirror, _)) = self.pull_fresh_verified()
                        && let Ok(Some((_, _, refreshed))) =
                            self.live_task_in_mirror(&refreshed_mirror, &task.uid)
                    {
                        return Ok(revision(&refreshed));
                    }
                    Ok(revision(&task))
                }
                Some(CommandStatus::Err(err)) => {
                    let message = format_command_error(plan.field, err);
                    let terminal = err.http_code.is_some_and(|code| {
                        (400..500).contains(&code) && !matches!(code, 408 | 429)
                    });
                    if terminal {
                        journal.resolve_and_scrub(&self.key, &task.uid, &plan.uuid)?;
                        Err(BackendError::Refused(message))
                    } else {
                        journal.mark_state(
                            &self.key,
                            &task.uid,
                            &plan.uuid,
                            StateUpdate {
                                state: WriteState::Uncertain,
                                reason: Some(&message),
                                observed_value: None,
                                observed_revision: None,
                                observed_time_ms: post_observed(),
                            },
                        )?;
                        Err(BackendError::WriteUncertain(message))
                    }
                }
                Some(CommandStatus::Ok(other)) => {
                    let message = format!(
                        "Todoist returned unexpected sync_status `{other}` for {label} edit"
                    );
                    journal.mark_state(
                        &self.key,
                        &task.uid,
                        &plan.uuid,
                        StateUpdate {
                            state: WriteState::Uncertain,
                            reason: Some(&message),
                            observed_value: None,
                            observed_revision: None,
                            observed_time_ms: post_observed(),
                        },
                    )?;
                    Err(BackendError::WriteUncertain(message))
                }
                None => {
                    let message = format!(
                        "Todoist response omitted sync_status for the submitted {label} command"
                    );
                    journal.mark_state(
                        &self.key,
                        &task.uid,
                        &plan.uuid,
                        StateUpdate {
                            state: WriteState::Uncertain,
                            reason: Some(&message),
                            observed_value: None,
                            observed_revision: None,
                            observed_time_ms: post_observed(),
                        },
                    )?;
                    Err(BackendError::WriteUncertain(message))
                }
            },
            Err((api_err, sent)) => {
                if !sent {
                    if !plan.was_retry {
                        journal.resolve_and_scrub(&self.key, &task.uid, &plan.uuid)?;
                    }
                    return Err(api_err.error);
                }
                let refused_before_exec =
                    matches!(api_err.error, BackendError::TokenRejected) || api_err.is_refusal;
                if refused_before_exec {
                    if plan.was_retry {
                        let reason = api_err.error.to_string();
                        journal.mark_state(
                            &self.key,
                            &task.uid,
                            &plan.uuid,
                            StateUpdate {
                                state: WriteState::NeedsReconciliation,
                                reason: Some(&reason),
                                observed_value: None,
                                observed_revision: None,
                                observed_time_ms: post_observed(),
                            },
                        )?;
                    } else {
                        journal.resolve_and_scrub(&self.key, &task.uid, &plan.uuid)?;
                    }
                    Err(api_err.error)
                } else {
                    let message = format!(
                        "Todoist {label} edit outcome is uncertain: {}",
                        api_err.error
                    );
                    journal.mark_state(
                        &self.key,
                        &task.uid,
                        &plan.uuid,
                        StateUpdate {
                            state: WriteState::Uncertain,
                            reason: Some(&message),
                            observed_value: None,
                            observed_revision: None,
                            observed_time_ms: post_observed(),
                        },
                    )?;
                    Err(BackendError::WriteUncertain(message))
                }
            }
        }
    }

    fn delete(&self, _uid: TaskUid, _expected: Option<Revision>) -> Result<(), BackendError> {
        Err(Self::unsupported("deleting tasks"))
    }

    fn adopt(
        &self,
        _path: String,
        _uid: TaskUid,
        _key: TaskKey,
        _now: jiff::Timestamp,
        _possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Task, BackendError> {
        Err(Self::unsupported("adopting tasks"))
    }

    fn adopt_reserving_key(
        &self,
        _path: String,
        _uid: TaskUid,
        _prefix: String,
        _floor: u32,
        _now: jiff::Timestamp,
        _possible_duplicate_of: Option<TaskUid>,
    ) -> Result<Option<Task>, BackendError> {
        Err(Self::unsupported("adopting tasks"))
    }

    fn allocate_key_number(&self, _prefix: String) -> Result<Option<u32>, BackendError> {
        Err(Self::unsupported("allocating key numbers"))
    }

    fn persist_high_water(&self, _min_value: u32) -> Result<(), BackendError> {
        if !self.capabilities().any_write() {
            return Err(Self::unsupported("persisting key high-water mark"));
        }
        Ok(())
    }

    fn reserve_next_key_number(&self, _floor: u32) -> Result<Option<u32>, BackendError> {
        Err(Self::unsupported("reserving key numbers"))
    }

    fn remove_transfer(&self, _from_key: TaskKey, _uid: TaskUid) -> Result<(), BackendError> {
        Err(Self::unsupported("removing transfer records"))
    }

    // The pull has already written this project's rows, together with every other project's.
    fn scan_for_reconcile(
        &self,
        _since: Option<Cursor>,
    ) -> Result<Option<ChangeSet>, BackendError> {
        self.pull()?;
        Ok(None)
    }

    fn scan(&self, _since: Option<Cursor>) -> Result<ChangeSet, BackendError> {
        let (config, tasks) = self.rows()?;
        let cursor = projection::fingerprint(&config.render_toml(), &tasks);
        let observed = tasks
            .iter()
            .map(|task| Observed {
                path: task.uid.as_str().to_string(),
                uid: Some(task.uid.clone()),
                revision: revision(task),
                unsafe_dependency_target: false,
                unidentified_dependencies: Vec::new(),
            })
            .collect();
        Ok(ChangeSet::Snapshot {
            snapshot: Snapshot {
                observed,
                complete: true,
                unreadable: Vec::new(),
                non_tasks: Vec::new(),
                unmaterialised: Vec::new(),
                unreadable_keys: Vec::new(),
                unidentified_parents: Vec::new(),
                hidden_sub_task_uids: Default::default(),
                sub_tasks_incomplete: false,
                sub_task_projects: Vec::new(),
                path_filter: None,
            },
            tasks: tasks
                .into_iter()
                .map(|task| (task.uid.as_str().to_string(), task))
                .collect(),
            cursor: Some(cursor),
        })
    }

    fn has_authoritative_snapshots(&self) -> bool {
        true
    }

    fn snapshots_are_complete_truth(&self) -> bool {
        true
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn exact_body(&self) -> bool {
        true
    }

    fn exact_tags(&self) -> bool {
        true
    }

    fn has_pending_write(&self, uid: TaskUid) -> Result<bool, BackendError> {
        if !writes::journal_exists(&self.conn.registry.root)? {
            return Ok(false);
        }
        Ok(WriteJournal::open(&self.conn.registry.root)?
            .get(&self.key, &uid)?
            .is_some())
    }

    fn store_id(&self) -> Result<Option<String>, BackendError> {
        Ok(Some(self.key.clone()))
    }

    fn supports_custom_priorities(&self) -> Result<bool, BackendError> {
        Ok(true)
    }

    fn supports_parent(&self) -> Result<bool, BackendError> {
        Ok(true)
    }
}
