use notify::{Config, Event, EventKind, PathOp, PollWatcher, Watcher};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(250);
pub const DEFAULT_MAX_DEBOUNCE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
struct PendingRefresh {
    deadline: Instant,
    max_deadline: Instant,
}

struct WatchedRoot {
    root: PathBuf,
    raw_root: PathBuf,
    known_paths: HashSet<PathBuf>,
}

#[derive(Default)]
struct WatchState {
    roots: HashMap<String, WatchedRoot>,
    runtime_errors: HashMap<String, String>,
    sync_errors: HashMap<String, String>,
}

enum WatchMsg {
    FsEvent(Event),
    FsError(notify::Error),
    SyncRoots(Vec<(String, PathBuf)>),
    SetKnownPaths {
        project_id: String,
        paths: HashSet<PathBuf>,
    },
    Flush(mpsc::Sender<()>),
    Shutdown,
}

pub struct ProjectWatcher {
    msg_tx: mpsc::Sender<WatchMsg>,
    state: Arc<Mutex<WatchState>>,
    events_rx: async_channel::Receiver<String>,
    handle: Option<JoinHandle<()>>,
}

impl ProjectWatcher {
    pub fn new(debounce: Duration) -> Result<Self, notify::Error> {
        Self::with_factory(debounce, |cb| {
            notify::recommended_watcher(cb).map(|w| Box::new(w) as Box<dyn Watcher + Send>)
        })
    }

    pub fn new_polling(debounce: Duration, poll_interval: Duration) -> Result<Self, notify::Error> {
        Self::with_factory(debounce, move |cb| {
            PollWatcher::new(
                cb,
                Config::default()
                    .with_poll_interval(poll_interval)
                    .with_compare_contents(true),
            )
            .map(|w| Box::new(w) as Box<dyn Watcher + Send>)
        })
    }

    pub fn new_silent(debounce: Duration) -> Result<Self, notify::Error> {
        Self::with_factory(debounce, |_| {
            Ok(Box::new(notify::NullWatcher) as Box<dyn Watcher + Send>)
        })
    }

    fn with_factory<F>(debounce: Duration, factory: F) -> Result<Self, notify::Error>
    where
        F: FnOnce(
            Box<dyn Fn(Result<Event, notify::Error>) + Send + 'static>,
        ) -> Result<Box<dyn Watcher + Send>, notify::Error>,
    {
        let (msg_tx, msg_rx) = mpsc::channel();
        let (events_tx, events_rx) = async_channel::unbounded();
        let state = Arc::new(Mutex::new(WatchState::default()));

        let watcher_tx = msg_tx.clone();
        let watcher = factory(Box::new(
            move |res: Result<Event, notify::Error>| match res {
                Ok(event) => {
                    let _ = watcher_tx.send(WatchMsg::FsEvent(event));
                }
                Err(err) => {
                    let _ = watcher_tx.send(WatchMsg::FsError(err));
                }
            },
        ))?;

        let worker_state = Arc::clone(&state);
        let max_wait = debounce.max(DEFAULT_MAX_DEBOUNCE);
        let handle = std::thread::Builder::new()
            .name("cadet-watcher".into())
            .spawn(move || {
                run_debouncer(watcher, msg_rx, worker_state, events_tx, debounce, max_wait)
            })
            .expect("failed to spawn cadet-watcher thread");

        Ok(Self {
            msg_tx,
            state,
            events_rx,
            handle: Some(handle),
        })
    }

    pub fn with_default_debounce() -> Result<Self, notify::Error> {
        Self::new(DEFAULT_DEBOUNCE)
    }

    pub fn events(&self) -> async_channel::Receiver<String> {
        self.events_rx.clone()
    }

    pub fn errors(&self) -> HashMap<String, String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut combined = st.runtime_errors.clone();
        for (id, err) in &st.sync_errors {
            combined.insert(id.clone(), err.clone());
        }
        combined
    }

    pub fn sync_roots(&mut self, roots: Vec<(String, PathBuf)>) {
        let _ = self.msg_tx.send(WatchMsg::SyncRoots(roots));
    }

    pub fn set_known_paths(&mut self, project_id: &str, paths: HashSet<PathBuf>) {
        let _ = self.msg_tx.send(WatchMsg::SetKnownPaths {
            project_id: project_id.to_string(),
            paths,
        });
    }

    pub fn flush(&self) {
        let (tx, rx) = mpsc::channel();
        if self.msg_tx.send(WatchMsg::Flush(tx)).is_ok() {
            let _ = rx.recv();
        }
    }
}

impl Drop for ProjectWatcher {
    fn drop(&mut self) {
        let _ = self.msg_tx.send(WatchMsg::Shutdown);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn apply_sync_roots(
    watcher: &mut dyn Watcher,
    watched_paths: &mut HashMap<String, PathBuf>,
    state: &Arc<Mutex<WatchState>>,
    roots: Vec<(String, PathBuf)>,
) {
    let desired: HashMap<String, (PathBuf, PathBuf)> = roots
        .into_iter()
        .map(|(id, raw)| {
            let canonical = std::fs::canonicalize(&raw).unwrap_or_else(|_| raw.clone());
            (id, (canonical, raw))
        })
        .collect();

    let old_unique: HashSet<PathBuf> = watched_paths.values().cloned().collect();
    let new_unique: HashSet<PathBuf> = desired.values().map(|(c, _)| c.clone()).collect();

    let mut paths_to_remove: Vec<PathBuf> = old_unique.difference(&new_unique).cloned().collect();
    let mut paths_to_add: Vec<PathBuf> = new_unique.difference(&old_unique).cloned().collect();
    paths_to_remove.sort_by(|a, b| b.cmp(a));
    paths_to_add.sort();

    let mut add_errors: HashMap<PathBuf, String> = HashMap::new();
    let mut commit_error: Option<String> = None;

    if !paths_to_remove.is_empty() || !paths_to_add.is_empty() {
        let mut ops: Vec<PathOp> = paths_to_remove
            .iter()
            .cloned()
            .map(PathOp::unwatch)
            .chain(paths_to_add.iter().cloned().map(PathOp::watch_recursive))
            .collect();
        while !ops.is_empty() {
            match watcher.update_paths(ops) {
                Ok(()) => break,
                Err(err) => match err.origin {
                    Some(PathOp::Watch(path, _)) => {
                        add_errors.insert(path, err.source.to_string());
                        ops = err.remaining;
                    }
                    Some(PathOp::Unwatch(_)) => {
                        ops = err.remaining;
                    }
                    _ => {
                        commit_error = Some(err.source.to_string());
                        break;
                    }
                },
            }
        }
    }

    let mut next_watched: HashMap<String, PathBuf> = HashMap::new();
    let mut changed_ids: Vec<String> = Vec::new();
    let mut next_sync_errors: HashMap<String, String> = HashMap::new();

    let has_commit_error = commit_error.is_some();
    if let Some(err) = commit_error {
        next_sync_errors.insert("_watcher".into(), err);
    }

    for (id, (canonical, _)) in &desired {
        if watched_paths.get(id) != Some(canonical) {
            changed_ids.push(id.clone());
        }
        if let Some(err) = add_errors.get(canonical) {
            next_sync_errors.insert(id.clone(), err.clone());
        } else {
            next_watched.insert(id.clone(), canonical.clone());
        }
    }

    if !has_commit_error {
        *watched_paths = next_watched;
    }

    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    st.sync_errors = next_sync_errors;
    st.roots.retain(|id, _| desired.contains_key(id));
    st.runtime_errors
        .retain(|id, _| id == "_watcher" || desired.contains_key(id));
    for id in &changed_ids {
        st.runtime_errors.remove(id);
    }
    for (id, (canonical, raw)) in desired {
        let known_paths = st
            .roots
            .get(&id)
            .filter(|r| r.root == canonical)
            .map(|r| r.known_paths.clone())
            .unwrap_or_default();
        st.roots.insert(
            id,
            WatchedRoot {
                root: canonical,
                raw_root: raw,
                known_paths,
            },
        );
    }
}

fn apply_set_known_paths(
    state: &Arc<Mutex<WatchState>>,
    project_id: &str,
    paths: HashSet<PathBuf>,
) {
    let normalized: HashSet<PathBuf> = paths
        .into_iter()
        .map(|path| std::fs::canonicalize(&path).unwrap_or(path))
        .collect();
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = st.roots.get_mut(project_id) {
        entry.known_paths = normalized;
    }
}

fn run_debouncer(
    mut watcher: Box<dyn Watcher + Send>,
    rx: mpsc::Receiver<WatchMsg>,
    state: Arc<Mutex<WatchState>>,
    tx: async_channel::Sender<String>,
    debounce: Duration,
    max_wait: Duration,
) {
    let mut watched_paths: HashMap<String, PathBuf> = HashMap::new();
    let mut pending: HashMap<String, PendingRefresh> = HashMap::new();
    loop {
        let next_deadline = pending.values().map(|entry| entry.deadline).min();
        let msg = match next_deadline {
            Some(deadline) => {
                let wait = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(wait) {
                    Ok(msg) => Some(msg),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            None => match rx.recv() {
                Ok(msg) => Some(msg),
                Err(_) => break,
            },
        };

        if let Some(msg) = msg {
            match msg {
                WatchMsg::FsEvent(event) => {
                    let ids = matched_projects(&event, &state);
                    if !ids.is_empty() {
                        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                        st.runtime_errors.remove("_watcher");
                        for project_id in &ids {
                            st.runtime_errors.remove(project_id);
                        }
                    }
                    let now = Instant::now();
                    for project_id in ids {
                        pending
                            .entry(project_id)
                            .and_modify(|entry| {
                                entry.deadline = (now + debounce).min(entry.max_deadline);
                            })
                            .or_insert_with(|| {
                                let max_deadline = now + max_wait;
                                PendingRefresh {
                                    deadline: (now + debounce).min(max_deadline),
                                    max_deadline,
                                }
                            });
                    }
                }
                WatchMsg::FsError(err) => {
                    record_watch_error(&err, &state);
                }
                WatchMsg::SyncRoots(roots) => {
                    apply_sync_roots(&mut *watcher, &mut watched_paths, &state, roots);
                }
                WatchMsg::SetKnownPaths { project_id, paths } => {
                    apply_set_known_paths(&state, &project_id, paths);
                }
                WatchMsg::Flush(done) => {
                    let _ = done.send(());
                }
                WatchMsg::Shutdown => break,
            }
        }

        let now = Instant::now();
        let ready: Vec<String> = pending
            .iter()
            .filter(|(_, entry)| entry.deadline <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ready {
            pending.remove(&id);
            let _ = tx.send_blocking(id);
        }
    }
}

fn record_watch_error(err: &notify::Error, state: &Arc<Mutex<WatchState>>) {
    let resolved_paths: Vec<(&PathBuf, Option<PathBuf>)> = err
        .paths
        .iter()
        .map(|p| (p, std::fs::canonicalize(p).ok()))
        .collect();
    let msg = err.to_string();
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    let matching_ids: Vec<String> = st
        .roots
        .iter()
        .filter_map(|(project_id, watched)| {
            let hits = resolved_paths.iter().any(|(raw, canon)| {
                canon
                    .as_deref()
                    .is_some_and(|c| c.starts_with(&watched.root))
                    || raw.starts_with(&watched.root)
                    || raw.starts_with(&watched.raw_root)
            });
            hits.then(|| project_id.clone())
        })
        .collect();
    if matching_ids.is_empty() {
        st.runtime_errors.insert("_watcher".into(), msg);
    } else {
        for project_id in matching_ids {
            st.runtime_errors.insert(project_id, msg.clone());
        }
    }
}

fn matched_projects(event: &Event, state: &Arc<Mutex<WatchState>>) -> Vec<String> {
    if event.need_rescan() {
        let st = state.lock().unwrap_or_else(|e| e.into_inner());
        return st.roots.keys().cloned().collect();
    }
    if matches!(event.kind, EventKind::Access(_)) {
        return Vec::new();
    }
    let resolved_paths: Vec<(&PathBuf, Option<PathBuf>)> = event
        .paths
        .iter()
        .map(|raw_path| (raw_path, std::fs::canonicalize(raw_path).ok()))
        .collect();

    let mut hits = Vec::new();
    let mut to_probe: Vec<(String, PathBuf)> = Vec::new();
    {
        let st = state.lock().unwrap_or_else(|e| e.into_inner());
        for (raw_path, canonical) in &resolved_paths {
            for (project_id, watched) in &st.roots {
                let matched = canonical
                    .as_deref()
                    .and_then(|c| {
                        c.strip_prefix(&watched.root)
                            .ok()
                            .map(|rel| (rel, c.to_path_buf()))
                    })
                    .or_else(|| {
                        raw_path
                            .strip_prefix(&watched.root)
                            .ok()
                            .map(|rel| (rel, watched.root.join(rel)))
                    })
                    .or_else(|| {
                        raw_path
                            .strip_prefix(&watched.raw_root)
                            .ok()
                            .map(|rel| (rel, watched.root.join(rel)))
                    });
                let Some((rel, normalized)) = matched else {
                    continue;
                };
                if is_ignored_relative_path(rel) {
                    continue;
                }
                if rel == Path::new("project.toml") {
                    if !hits.contains(project_id) {
                        hits.push(project_id.clone());
                    }
                } else if rel
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                {
                    if watched.known_paths.contains(&normalized) {
                        if !hits.contains(project_id) {
                            hits.push(project_id.clone());
                        }
                    } else {
                        to_probe.push((project_id.clone(), normalized));
                    }
                }
            }
        }
    }

    let mut newly_known = Vec::new();
    for (project_id, path) in to_probe {
        if probe_task_file(&path) {
            if !hits.contains(&project_id) {
                hits.push(project_id.clone());
            }
            newly_known.push((project_id, path));
        }
    }

    if !newly_known.is_empty() {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        for (project_id, path) in newly_known {
            if let Some(watched) = st.roots.get_mut(&project_id)
                && path.starts_with(&watched.root)
            {
                watched.known_paths.insert(path);
            }
        }
    }

    hits
}

fn is_ignored_relative_path(rel: &Path) -> bool {
    rel.components().any(|comp| {
        let Component::Normal(name) = comp else {
            return false;
        };
        let s = name.to_string_lossy();
        s.starts_with('.') || s.contains(".tmp")
    })
}

pub(crate) fn probe_task_file(path: &Path) -> bool {
    const PROBE_BYTES: usize = 2048;

    if is_placeholder(path).unwrap_or(true) {
        return false;
    }
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return false,
    };
    let mut buf = [0u8; PROBE_BYTES];
    let n = match file.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return false,
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    match has_state_in_frontmatter(&head) {
        Some(found) => found,
        None if n < PROBE_BYTES => false,
        None => std::fs::read_to_string(path)
            .ok()
            .and_then(|full| has_state_in_frontmatter(&full))
            .unwrap_or(false),
    }
}

fn has_state_in_frontmatter(src: &str) -> Option<bool> {
    let mut lines = src.lines();
    if lines.next() != Some("---") {
        return Some(false);
    }
    let mut has_state = false;
    for line in lines {
        if line == "---" {
            return Some(has_state);
        }
        if line
            .split_once(':')
            .is_some_and(|(k, _)| k.trim() == "state")
        {
            has_state = true;
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn is_placeholder(path: &Path) -> std::io::Result<bool> {
    use std::os::macos::fs::MetadataExt;
    const SF_DATALESS: u32 = 0x4000_0000;
    if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
        let sidecar = dir.join(format!(".{}.icloud", name.to_string_lossy()));
        if sidecar.exists() {
            return Ok(true);
        }
    }
    Ok(std::fs::metadata(path)?.st_flags() & SF_DATALESS != 0)
}

#[cfg(not(target_os = "macos"))]
fn is_placeholder(_path: &Path) -> std::io::Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recv_within(rx: &async_channel::Receiver<String>, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        loop {
            match rx.try_recv() {
                Ok(val) => return Some(val),
                Err(async_channel::TryRecvError::Closed) => return None,
                Err(async_channel::TryRecvError::Empty) => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    #[test]
    fn matched_projects_filters_dotfiles_tmp_notes_and_matches_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let known = root.join("deleted-task.md");
        let state = Arc::new(Mutex::new(WatchState {
            roots: HashMap::from([(
                "proj".into(),
                WatchedRoot {
                    root: root.clone(),
                    raw_root: dir.path().to_path_buf(),
                    known_paths: HashSet::from([known.clone()]),
                },
            )]),
            runtime_errors: HashMap::new(),
            sync_errors: HashMap::new(),
        }));

        std::fs::create_dir_all(root.join(".obsidian")).unwrap();
        let hidden = root.join(".obsidian/secret.md");
        std::fs::write(&hidden, "---\nstate: todo\n---\nHidden\n").unwrap();
        let note = root.join("note.md");
        std::fs::write(&note, "---\ntitle: Note\n---\nstate: prose\n").unwrap();
        let tmp = root.join("draft.md.tmp.123");
        std::fs::write(&tmp, "---\nstate: todo\n---\nTemp\n").unwrap();
        let task = root.join("task.md");
        std::fs::write(&task, "---\r\nstate: todo\r\ntitle: Task\r\n---\r\n").unwrap();
        let wide_task = root.join("wide.md");
        let padding = "x".repeat(2200);
        std::fs::write(
            &wide_task,
            format!("---\nnote: {padding}\nstate: doing\n---\nBody\n"),
        )
        .unwrap();
        let cfg = root.join("project.toml");

        let ev = |path: PathBuf| Event::new(EventKind::Any).add_path(path);
        assert!(matched_projects(&ev(hidden), &state).is_empty());
        assert!(matched_projects(&ev(note), &state).is_empty());
        assert!(matched_projects(&ev(tmp), &state).is_empty());
        assert_eq!(matched_projects(&ev(task.clone()), &state), vec!["proj"]);
        assert_eq!(matched_projects(&ev(wide_task), &state), vec!["proj"]);
        assert_eq!(matched_projects(&ev(cfg), &state), vec!["proj"]);
        assert_eq!(matched_projects(&ev(known), &state), vec!["proj"]);
        let rescan = Event::new(EventKind::Any).set_flag(notify::event::Flag::Rescan);
        assert_eq!(matched_projects(&rescan, &state), vec!["proj"]);

        assert!(
            state.lock().unwrap().roots["proj"]
                .known_paths
                .contains(&task)
        );
    }

    #[test]
    fn recommended_watcher_syncs_and_unwatches_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = ProjectWatcher::with_default_debounce().unwrap();
        watcher.sync_roots(vec![("proj".into(), dir.path().to_path_buf())]);
        watcher.flush();
        assert!(watcher.errors().is_empty());
        watcher.sync_roots(vec![]);
        watcher.flush();
        assert!(watcher.errors().is_empty());
    }

    #[test]
    fn watcher_emits_for_task_config_and_known_deletion_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let known = root.join("existing.md");
        std::fs::write(&known, "placeholder").unwrap();

        let mut watcher =
            ProjectWatcher::new_polling(Duration::from_millis(50), Duration::from_millis(40))
                .unwrap();
        watcher.sync_roots(vec![("proj".into(), dir.path().to_path_buf())]);
        watcher.flush();
        assert!(watcher.errors().is_empty());
        let rx = watcher.events();

        std::fs::create_dir_all(root.join(".obsidian")).unwrap();
        std::fs::write(
            root.join(".obsidian/secret.md"),
            "---\nstate: todo\n---\nHidden\n",
        )
        .unwrap();
        std::fs::write(
            root.join("note.md"),
            "---\ntitle: Just a note\n---\nstate: not-frontmatter\n",
        )
        .unwrap();
        std::fs::write(
            root.join("draft.md.tmp.123"),
            "---\nstate: todo\n---\nTemp\n",
        )
        .unwrap();
        assert_eq!(recv_within(&rx, Duration::from_millis(250)), None);

        std::fs::write(
            root.join("task.md"),
            "---\nstate: todo\ntitle: Watched task\n---\nBody\n",
        )
        .unwrap();
        assert_eq!(
            recv_within(&rx, Duration::from_secs(5)).as_deref(),
            Some("proj")
        );

        std::fs::write(root.join("project.toml"), "[project]\nid = \"proj\"\n").unwrap();
        assert_eq!(
            recv_within(&rx, Duration::from_secs(5)).as_deref(),
            Some("proj")
        );

        watcher.set_known_paths("proj", HashSet::from([known.clone()]));
        watcher.flush();
        std::fs::remove_file(&known).unwrap();
        assert_eq!(
            recv_within(&rx, Duration::from_secs(5)).as_deref(),
            Some("proj")
        );
    }

    #[test]
    fn matched_projects_handles_nested_toml_non_canonical_deletes_and_icloud_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let real_root = std::fs::canonicalize(dir.path().join("real")).unwrap_or_else(|_| {
            std::fs::create_dir_all(dir.path().join("real")).unwrap();
            std::fs::canonicalize(dir.path().join("real")).unwrap()
        });
        let alias_root = dir.path().join("alias");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_root, &alias_root).unwrap();
        #[cfg(not(unix))]
        let alias_root = dir.path().join("real");

        let deleted_known = real_root.join("sub/deleted.md");
        let state = Arc::new(Mutex::new(WatchState {
            roots: HashMap::from([(
                "proj".into(),
                WatchedRoot {
                    root: real_root.clone(),
                    raw_root: alias_root.clone(),
                    known_paths: HashSet::from([deleted_known]),
                },
            )]),
            runtime_errors: HashMap::new(),
            sync_errors: HashMap::new(),
        }));

        std::fs::create_dir_all(real_root.join("sub")).unwrap();
        let nested_toml = real_root.join("sub/project.toml");
        std::fs::write(&nested_toml, "[project]\nid = \"nested\"\n").unwrap();
        let ev = |path: PathBuf| Event::new(EventKind::Any).add_path(path);
        assert!(matched_projects(&ev(nested_toml), &state).is_empty());

        let evicted = real_root.join("evicted.md");
        std::fs::write(&evicted, "---\nstate: todo\ntitle: Evicted\n---\n").unwrap();
        std::fs::write(real_root.join(".evicted.md.icloud"), "placeholder").unwrap();
        assert!(matched_projects(&ev(evicted), &state).is_empty());

        let deleted_via_raw = alias_root.join("sub/deleted.md");
        assert_eq!(matched_projects(&ev(deleted_via_raw), &state), vec!["proj"]);

        let path_err = notify::Error::generic("watch failure").add_path(real_root.join("task.md"));
        record_watch_error(&path_err, &state);
        assert!(
            state
                .lock()
                .unwrap()
                .runtime_errors
                .get("proj")
                .is_some_and(|m| m.contains("watch failure"))
        );

        let global_err = notify::Error::generic("global failure");
        record_watch_error(&global_err, &state);
        assert!(
            state
                .lock()
                .unwrap()
                .runtime_errors
                .get("_watcher")
                .is_some_and(|m| m.contains("global failure"))
        );

        let (msg_tx, msg_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = async_channel::bounded(4);
        let state_for_thread = Arc::clone(&state);
        let handle = std::thread::spawn(move || {
            run_debouncer(
                Box::new(notify::NullWatcher),
                msg_rx,
                state_for_thread,
                ev_tx,
                Duration::from_millis(5),
                Duration::from_millis(50),
            );
        });
        msg_tx
            .send(WatchMsg::FsEvent(ev(alias_root.join("sub/deleted.md"))))
            .unwrap();
        assert_eq!(
            recv_within(&ev_rx, Duration::from_secs(2)).as_deref(),
            Some("proj")
        );
        msg_tx.send(WatchMsg::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(state.lock().unwrap().runtime_errors.is_empty());
    }

    #[test]
    fn sync_roots_keeps_shared_directory_watched_when_one_project_removed() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();

        let mut watcher =
            ProjectWatcher::new_polling(Duration::from_millis(50), Duration::from_millis(40))
                .unwrap();
        watcher.sync_roots(vec![
            ("p1".into(), dir.path().to_path_buf()),
            ("p2".into(), dir.path().to_path_buf()),
        ]);
        watcher.sync_roots(vec![("p2".into(), dir.path().to_path_buf())]);
        watcher.flush();
        assert!(watcher.errors().is_empty());
        let rx = watcher.events();

        std::fs::write(
            root.join("shared-task.md"),
            "---\nstate: todo\ntitle: Shared watched\n---\nBody\n",
        )
        .unwrap();
        assert_eq!(
            recv_within(&rx, Duration::from_secs(5)).as_deref(),
            Some("p2")
        );
    }

    #[test]
    fn sync_roots_batches_path_mutations_and_skips_unchanged_syncs() {
        use notify::{EventHandler, RecursiveMode, UpdatePathsError, WatcherKind};

        #[derive(Default)]
        struct BatchStats {
            commits: usize,
            added: Vec<PathBuf>,
            removed: Vec<PathBuf>,
            fail_on: Option<PathBuf>,
            fail_unwatch_on: Option<PathBuf>,
            fail_commit_once: bool,
        }

        struct RecordingWatcher {
            stats: Arc<Mutex<BatchStats>>,
        }

        impl Watcher for RecordingWatcher {
            fn new<F: EventHandler>(_eh: F, _cfg: Config) -> notify::Result<Self> {
                unreachable!()
            }

            fn watch(&mut self, _path: &Path, _mode: RecursiveMode) -> notify::Result<()> {
                panic!("sync_roots must batch via update_paths instead of calling watch directly");
            }

            fn unwatch(&mut self, _path: &Path) -> notify::Result<()> {
                panic!(
                    "sync_roots must batch via update_paths instead of calling unwatch directly"
                );
            }

            fn update_paths(&mut self, ops: Vec<PathOp>) -> Result<(), UpdatePathsError> {
                let mut st = self.stats.lock().unwrap();
                st.commits += 1;
                if st.fail_commit_once {
                    st.fail_commit_once = false;
                    return Err(UpdatePathsError::new(
                        notify::Error::generic("restart failed"),
                        None,
                        Vec::new(),
                    ));
                }
                let mut iter = ops.into_iter();
                while let Some(op) = iter.next() {
                    match op {
                        PathOp::Watch(ref path, _) => {
                            if st.fail_on.as_deref() == Some(path.as_path()) {
                                let err = notify::Error::path_not_found().add_path(path.clone());
                                return Err(UpdatePathsError::new(err, Some(op), iter.collect()));
                            }
                            st.added.push(path.clone());
                        }
                        PathOp::Unwatch(ref path) => {
                            if st.fail_unwatch_on.as_deref() == Some(path.as_path()) {
                                let err = notify::Error::watch_not_found().add_path(path.clone());
                                return Err(UpdatePathsError::new(err, Some(op), iter.collect()));
                            }
                            st.removed.push(path.clone());
                        }
                        other => {
                            return Err(UpdatePathsError::new(
                                notify::Error::generic("unsupported op"),
                                Some(other),
                                iter.collect(),
                            ));
                        }
                    }
                }
                Ok(())
            }

            fn kind() -> WatcherKind {
                WatcherKind::NullWatcher
            }
        }

        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let dir3 = tempfile::tempdir().unwrap();
        let dir4 = tempfile::tempdir().unwrap();
        let dir1_canon = std::fs::canonicalize(dir1.path()).unwrap();
        let dir3_root = std::fs::canonicalize(dir3.path()).unwrap();
        let missing = dir3_root.join("a-missing");
        let dir3_valid = dir3_root.join("z-valid");
        std::fs::create_dir_all(&dir3_valid).unwrap();

        let stats = Arc::new(Mutex::new(BatchStats {
            fail_on: Some(missing.clone()),
            fail_unwatch_on: Some(dir1_canon),
            ..Default::default()
        }));
        let stats_for_factory = Arc::clone(&stats);
        let mut watcher = ProjectWatcher::with_factory(Duration::from_millis(50), move |_| {
            Ok(Box::new(RecordingWatcher {
                stats: stats_for_factory,
            }) as Box<dyn Watcher + Send>)
        })
        .unwrap();

        watcher.sync_roots(vec![
            ("p1".into(), dir1.path().to_path_buf()),
            ("p2".into(), dir2.path().to_path_buf()),
        ]);
        watcher.flush();

        {
            let st = stats.lock().unwrap();
            assert_eq!(st.commits, 1);
            assert_eq!(st.added.len(), 2);
            assert!(st.removed.is_empty());
        }
        assert!(watcher.errors().is_empty());

        watcher.sync_roots(vec![
            ("p1".into(), dir1.path().to_path_buf()),
            ("p2".into(), dir2.path().to_path_buf()),
        ]);
        watcher.flush();

        {
            let st = stats.lock().unwrap();
            assert_eq!(st.commits, 1);
            assert!(st.removed.is_empty());
        }

        watcher.sync_roots(vec![
            ("p2".into(), dir2.path().to_path_buf()),
            ("p3".into(), dir3_valid.clone()),
            ("bad".into(), missing.clone()),
        ]);
        watcher.flush();

        {
            let st = stats.lock().unwrap();
            assert_eq!(st.commits, 4);
            assert!(st.removed.is_empty());
            assert_eq!(st.added.len(), 3);
        }
        assert_eq!(
            watcher.errors().keys().cloned().collect::<Vec<_>>(),
            vec!["bad"]
        );

        watcher.sync_roots(vec![
            ("p2".into(), dir2.path().to_path_buf()),
            ("p3".into(), dir3_valid.clone()),
        ]);
        watcher.flush();

        {
            let st = stats.lock().unwrap();
            assert_eq!(st.commits, 4);
        }
        assert!(watcher.errors().is_empty());

        stats.lock().unwrap().fail_commit_once = true;
        watcher.sync_roots(vec![
            ("p2".into(), dir2.path().to_path_buf()),
            ("p3".into(), dir3_valid.clone()),
            ("p4".into(), dir4.path().to_path_buf()),
        ]);
        watcher.flush();

        assert!(
            watcher
                .errors()
                .get("_watcher")
                .is_some_and(|m| m.contains("restart failed"))
        );

        watcher.sync_roots(vec![
            ("p2".into(), dir2.path().to_path_buf()),
            ("p3".into(), dir3_valid),
            ("p4".into(), dir4.path().to_path_buf()),
        ]);
        watcher.flush();

        {
            let st = stats.lock().unwrap();
            assert_eq!(st.commits, 6);
            assert_eq!(st.added.len(), 4);
        }
        assert!(watcher.errors().is_empty());
    }

    #[test]
    fn debouncer_caps_wait_under_sustained_events_and_coalesces_short_bursts() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let task = root.join("task.md");
        std::fs::write(&task, "---\nstate: todo\ntitle: Active\n---\n").unwrap();

        let state = Arc::new(Mutex::new(WatchState {
            roots: HashMap::from([(
                "proj".into(),
                WatchedRoot {
                    root: root.clone(),
                    raw_root: dir.path().to_path_buf(),
                    known_paths: HashSet::from([task.clone()]),
                },
            )]),
            runtime_errors: HashMap::new(),
            sync_errors: HashMap::new(),
        }));

        let (msg_tx, msg_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = async_channel::bounded(32);
        let state_for_thread = Arc::clone(&state);
        let handle = std::thread::spawn(move || {
            run_debouncer(
                Box::new(notify::NullWatcher),
                msg_rx,
                state_for_thread,
                ev_tx,
                Duration::from_millis(120),
                Duration::from_millis(240),
            );
        });

        let send_task_event = || {
            msg_tx
                .send(WatchMsg::FsEvent(
                    Event::new(EventKind::Any).add_path(task.clone()),
                ))
                .unwrap();
        };

        for _ in 0..3 {
            send_task_event();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            recv_within(&ev_rx, Duration::from_secs(2)).as_deref(),
            Some("proj")
        );
        assert_eq!(recv_within(&ev_rx, Duration::from_millis(180)), None);

        let mut emitted_during_burst = 0usize;
        let deadline = Instant::now() + Duration::from_secs(3);
        while emitted_during_burst < 2 && Instant::now() < deadline {
            send_task_event();
            std::thread::sleep(Duration::from_millis(30));
            while ev_rx.try_recv().is_ok() {
                emitted_during_burst += 1;
            }
        }
        assert!(
            emitted_during_burst >= 2,
            "expected sustained edits faster than debounce to keep emitting, got {emitted_during_burst}"
        );

        send_task_event();
        assert_eq!(
            recv_within(&ev_rx, Duration::from_secs(2)).as_deref(),
            Some("proj")
        );

        msg_tx.send(WatchMsg::Shutdown).unwrap();
        handle.join().unwrap();
    }
}
