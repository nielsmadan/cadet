use notify::{Config, Event, EventKind, PollWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(250);

struct WatchedRoot {
    root: PathBuf,
    raw_root: PathBuf,
    known_paths: HashSet<PathBuf>,
}

#[derive(Default)]
struct WatchState {
    roots: HashMap<String, WatchedRoot>,
    runtime_errors: HashMap<String, String>,
}

enum WatchMsg {
    FsEvent(Event),
    FsError(notify::Error),
    Shutdown,
}

pub struct ProjectWatcher {
    watcher: Box<dyn Watcher + Send>,
    msg_tx: mpsc::Sender<WatchMsg>,
    state: Arc<Mutex<WatchState>>,
    watched_paths: HashMap<String, PathBuf>,
    errors: HashMap<String, String>,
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
        let handle = std::thread::Builder::new()
            .name("cadet-watcher".into())
            .spawn(move || run_debouncer(msg_rx, worker_state, events_tx, debounce))
            .expect("failed to spawn cadet-watcher thread");

        Ok(Self {
            watcher,
            msg_tx,
            state,
            watched_paths: HashMap::new(),
            errors: HashMap::new(),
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
        for (id, err) in &self.errors {
            combined.insert(id.clone(), err.clone());
        }
        combined
    }

    pub fn sync_roots(&mut self, roots: Vec<(String, PathBuf)>) {
        let desired: HashMap<String, (PathBuf, PathBuf)> = roots
            .into_iter()
            .map(|(id, raw)| {
                let canonical = std::fs::canonicalize(&raw).unwrap_or_else(|_| raw.clone());
                (id, (canonical, raw))
            })
            .collect();

        let to_remove: Vec<String> = self
            .watched_paths
            .keys()
            .filter(|id| !desired.contains_key(*id))
            .cloned()
            .collect();
        for id in to_remove {
            if let Some(old_path) = self.watched_paths.remove(&id)
                && !self.watched_paths.values().any(|p| p == &old_path)
            {
                let _ = self.watcher.unwatch(&old_path);
            }
            self.errors.remove(&id);
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.roots.remove(&id);
            st.runtime_errors.remove(&id);
        }

        for (id, (canonical, raw)) in desired {
            let needs_watch = self.watched_paths.get(&id) != Some(&canonical);
            if needs_watch {
                if let Some(old_path) = self.watched_paths.remove(&id)
                    && !self.watched_paths.values().any(|p| p == &old_path)
                {
                    let _ = self.watcher.unwatch(&old_path);
                }
                if self.watched_paths.values().any(|p| p == &canonical) {
                    self.watched_paths.insert(id.clone(), canonical.clone());
                    self.errors.remove(&id);
                } else {
                    match self.watcher.watch(&canonical, RecursiveMode::Recursive) {
                        Ok(()) => {
                            self.watched_paths.insert(id.clone(), canonical.clone());
                            self.errors.remove(&id);
                        }
                        Err(err) => {
                            self.errors.insert(id.clone(), err.to_string());
                        }
                    }
                }
            }
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if needs_watch {
                st.runtime_errors.remove(&id);
            }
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

    pub fn set_known_paths(&mut self, project_id: &str, paths: HashSet<PathBuf>) {
        let normalized: HashSet<PathBuf> = paths
            .into_iter()
            .map(|path| std::fs::canonicalize(&path).unwrap_or(path))
            .collect();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = st.roots.get_mut(project_id) {
            entry.known_paths = normalized;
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

fn run_debouncer(
    rx: mpsc::Receiver<WatchMsg>,
    state: Arc<Mutex<WatchState>>,
    tx: async_channel::Sender<String>,
    debounce: Duration,
) {
    let mut pending: HashMap<String, Instant> = HashMap::new();
    loop {
        let next_deadline = pending.values().copied().min();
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
                    for project_id in ids {
                        pending.insert(project_id, Instant::now() + debounce);
                    }
                }
                WatchMsg::FsError(err) => {
                    record_watch_error(&err, &state);
                }
                WatchMsg::Shutdown => break,
            }
        }

        let now = Instant::now();
        let ready: Vec<String> = pending
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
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

fn probe_task_file(path: &Path) -> bool {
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
        assert!(watcher.errors().is_empty());
        watcher.sync_roots(vec![]);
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
            run_debouncer(msg_rx, state_for_thread, ev_tx, Duration::from_millis(5));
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
}
