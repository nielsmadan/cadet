use async_channel::{Receiver, Sender};
use notify::{Event, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const STABILITY_DEBOUNCE: Duration = Duration::from_millis(120);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftWatchEvent {
    ReadyToMerge {
        draft_path: PathBuf,
        project_id: String,
        uid: String,
        edited: String,
    },
    InvalidUtf8 {
        draft_path: PathBuf,
        project_id: String,
        uid: String,
    },
}

pub enum MergeOutcome {
    Merged(Vec<u8>),
    RetryPending,
    Failed,
}

enum DraftWatchMsg {
    Watch {
        draft_path: PathBuf,
        project_id: String,
        uid: String,
        dir: PathBuf,
        base: Vec<u8>,
    },
    Unwatch {
        draft_path: PathBuf,
    },
    FinishMerge {
        draft_path: PathBuf,
        outcome: MergeOutcome,
    },
    Retry {
        draft_path: PathBuf,
        delay: Duration,
    },
    FlushAll(mpsc::SyncSender<()>),
    FsEvent(Event),
    FsError,
    Stop,
}

struct WatchedDraft {
    draft_path: PathBuf,
    project_id: String,
    uid: String,
    dir: PathBuf,
    last_merged_bytes: Vec<u8>,
    last_attempted_bytes: Option<Vec<u8>>,
    pending_bytes: Option<Vec<u8>>,
    stable_at: Option<Instant>,
    retry_at: Option<Instant>,
    merging: bool,
}

#[cfg(not(test))]
struct TestHooks;

#[cfg(not(test))]
impl TestHooks {
    fn none() -> Self {
        Self
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}

#[cfg(test)]
struct RetrySender {
    msg_tx: mpsc::Sender<DraftWatchMsg>,
}

#[cfg(test)]
impl RetrySender {
    fn schedule_retry(&self, draft_path: &Path, delay: Duration) {
        let _ = self.msg_tx.send(DraftWatchMsg::Retry {
            draft_path: draft_path.to_path_buf(),
            delay,
        });
    }
}

#[cfg(test)]
struct BeforeReadContext<'a> {
    draft_path: &'a Path,
    retry_due: bool,
    retry_pending: bool,
    pending_bytes: Option<&'a [u8]>,
}

#[cfg(test)]
struct CheckSnapshot<'a> {
    draft_path: &'a Path,
    retry_due_before_read: bool,
    retry_pending: bool,
    stable_pending: bool,
    pending_bytes: Option<&'a [u8]>,
    merging: bool,
}

#[cfg(test)]
type BeforeReadHook = Box<dyn FnMut(BeforeReadContext<'_>) + Send>;

#[cfg(test)]
type AfterCheckHook = Box<dyn FnMut(CheckSnapshot<'_>) + Send>;

#[cfg(test)]
type FrozenClock = Arc<std::sync::Mutex<Option<Instant>>>;

#[cfg(test)]
#[derive(Default)]
struct TestHooks {
    before_read: Option<BeforeReadHook>,
    after_check: Option<AfterCheckHook>,
    clock: Option<FrozenClock>,
}

#[cfg(test)]
impl TestHooks {
    fn none() -> Self {
        Self::default()
    }

    fn now(&self) -> Instant {
        self.clock
            .as_ref()
            .and_then(|clock| *clock.lock().unwrap())
            .unwrap_or_else(Instant::now)
    }
}

pub struct DraftWatcher {
    msg_tx: mpsc::Sender<DraftWatchMsg>,
    event_rx: Receiver<DraftWatchEvent>,
    in_flight_events: Arc<AtomicUsize>,
    _watcher: Option<Box<dyn Watcher + Send>>,
    thread: Option<JoinHandle<()>>,
}

impl DraftWatcher {
    pub fn new() -> Self {
        Self::spawn(|_| TestHooks::none())
    }

    #[cfg(test)]
    fn new_with_hooks(build_hooks: impl FnOnce(RetrySender) -> TestHooks) -> Self {
        Self::spawn(|msg_tx| {
            build_hooks(RetrySender {
                msg_tx: msg_tx.clone(),
            })
        })
    }

    fn spawn(build_hooks: impl FnOnce(&mpsc::Sender<DraftWatchMsg>) -> TestHooks) -> Self {
        let (msg_tx, msg_rx) = mpsc::channel();
        let (event_tx, event_rx) = async_channel::unbounded();
        let in_flight_events = Arc::new(AtomicUsize::new(0));
        let hooks = build_hooks(&msg_tx);
        let fs_tx = msg_tx.clone();
        let watcher = notify::recommended_watcher(move |res: notify::Result<Event>| match res {
            Ok(event) => {
                let _ = fs_tx.send(DraftWatchMsg::FsEvent(event));
            }
            Err(_) => {
                let _ = fs_tx.send(DraftWatchMsg::FsError);
            }
        })
        .ok()
        .map(|w| Box::new(w) as Box<dyn Watcher + Send>);

        let thread_in_flight = Arc::clone(&in_flight_events);
        let thread = std::thread::Builder::new()
            .name("cadet-draft-watcher".into())
            .spawn(move || run_loop(msg_rx, event_tx, thread_in_flight, hooks))
            .expect("failed to spawn cadet-draft-watcher thread");

        Self {
            msg_tx,
            event_rx,
            in_flight_events,
            _watcher: watcher,
            thread: Some(thread),
        }
    }

    pub fn events(&self) -> Receiver<DraftWatchEvent> {
        self.event_rx.clone()
    }

    pub fn in_flight_events(&self) -> usize {
        self.in_flight_events.load(Ordering::SeqCst)
    }

    pub fn ack_event(&self) {
        self.in_flight_events.fetch_sub(1, Ordering::SeqCst);
    }

    pub fn watch(
        &mut self,
        draft_path: PathBuf,
        project_id: String,
        uid: String,
        dir: PathBuf,
        base: Vec<u8>,
    ) {
        if let Some(watcher) = self._watcher.as_mut() {
            let _ = watcher.watch(&dir, RecursiveMode::NonRecursive);
        }
        let _ = self.msg_tx.send(DraftWatchMsg::Watch {
            draft_path,
            project_id,
            uid,
            dir,
            base,
        });
    }

    pub fn unwatch(&mut self, draft_path: &Path, dir: &Path) {
        if let Some(watcher) = self._watcher.as_mut() {
            let _ = watcher.unwatch(dir);
        }
        let _ = self.msg_tx.send(DraftWatchMsg::Unwatch {
            draft_path: draft_path.to_path_buf(),
        });
    }

    pub fn finish_merge(&self, draft_path: &Path, outcome: MergeOutcome) {
        let _ = self.msg_tx.send(DraftWatchMsg::FinishMerge {
            draft_path: draft_path.to_path_buf(),
            outcome,
        });
    }

    pub fn schedule_retry(&self, draft_path: &Path, delay: Duration) {
        let _ = self.msg_tx.send(DraftWatchMsg::Retry {
            draft_path: draft_path.to_path_buf(),
            delay,
        });
    }

    pub fn flush_all_sync(&self) {
        let (tx, rx) = mpsc::sync_channel(1);
        if self.msg_tx.send(DraftWatchMsg::FlushAll(tx)).is_ok() {
            let _ = rx.recv();
        }
    }
}

impl Default for DraftWatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DraftWatcher {
    fn drop(&mut self) {
        let _ = self.msg_tx.send(DraftWatchMsg::Stop);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_loop(
    msg_rx: mpsc::Receiver<DraftWatchMsg>,
    event_tx: Sender<DraftWatchEvent>,
    in_flight_events: Arc<AtomicUsize>,
    mut hooks: TestHooks,
) {
    let mut watched: HashMap<PathBuf, WatchedDraft> = HashMap::new();
    loop {
        let next_wait = if watched.is_empty() {
            None
        } else {
            let now = hooks.now();
            let next_deadline = watched
                .values()
                .filter(|d| !d.merging)
                .flat_map(|d| [d.stable_at, d.retry_at])
                .flatten()
                .min()
                .map(|at| at.saturating_duration_since(now));
            Some(next_deadline.map_or(POLL_INTERVAL, |d| d.min(POLL_INTERVAL)))
        };

        let msg = match next_wait {
            Some(wait) => match msg_rx.recv_timeout(wait) {
                Ok(msg) => Some(msg),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match msg_rx.recv() {
                Ok(msg) => Some(msg),
                Err(_) => break,
            },
        };

        if let Some(msg) = msg {
            match msg {
                DraftWatchMsg::Watch {
                    draft_path,
                    project_id,
                    uid,
                    dir,
                    base,
                } => {
                    watched.insert(
                        draft_path.clone(),
                        WatchedDraft {
                            draft_path,
                            project_id,
                            uid,
                            dir,
                            last_merged_bytes: base,
                            last_attempted_bytes: None,
                            pending_bytes: None,
                            stable_at: None,
                            retry_at: None,
                            merging: false,
                        },
                    );
                }
                DraftWatchMsg::Unwatch { draft_path } => {
                    watched.remove(&draft_path);
                }
                DraftWatchMsg::FinishMerge {
                    draft_path,
                    outcome,
                } => {
                    if let Some(draft) = watched.get_mut(&draft_path) {
                        draft.merging = false;
                        match outcome {
                            MergeOutcome::Merged(base) => {
                                draft.last_merged_bytes = base;
                                draft.last_attempted_bytes = None;
                                draft.retry_at = None;
                                check_draft_now(
                                    draft,
                                    false,
                                    &event_tx,
                                    &in_flight_events,
                                    &mut hooks,
                                );
                            }
                            MergeOutcome::RetryPending => {}
                            MergeOutcome::Failed => {
                                draft.retry_at = None;
                            }
                        }
                    }
                }
                DraftWatchMsg::Retry { draft_path, delay } => {
                    if let Some(draft) = watched.get_mut(&draft_path) {
                        draft.retry_at = Some(hooks.now() + delay);
                    }
                }
                DraftWatchMsg::FlushAll(reply_tx) => {
                    for draft in watched.values_mut() {
                        check_draft_now(draft, true, &event_tx, &in_flight_events, &mut hooks);
                    }
                    let _ = reply_tx.send(());
                }
                DraftWatchMsg::FsEvent(event) => {
                    for draft in watched.values_mut() {
                        if event.paths.iter().any(|p| {
                            p == &draft.draft_path || p == &draft.dir || p.starts_with(&draft.dir)
                        }) {
                            check_draft_now(draft, false, &event_tx, &in_flight_events, &mut hooks);
                        }
                    }
                }
                DraftWatchMsg::FsError => {}
                DraftWatchMsg::Stop => break,
            }
        } else {
            for draft in watched.values_mut() {
                check_draft_now(draft, false, &event_tx, &in_flight_events, &mut hooks);
            }
        }
    }
}

struct ReadSample {
    bytes: Option<Vec<u8>>,
    before: Instant,
    after: Instant,
}

fn check_draft_now(
    draft: &mut WatchedDraft,
    force_immediate: bool,
    event_tx: &Sender<DraftWatchEvent>,
    in_flight_events: &Arc<AtomicUsize>,
    hooks: &mut TestHooks,
) {
    if draft.merging {
        return;
    }
    let before = hooks.now();
    #[cfg(test)]
    let retry_due_before_read = draft.retry_at.is_some_and(|at| before >= at);
    #[cfg(test)]
    if let Some(on_before_read) = hooks.before_read.as_mut() {
        on_before_read(BeforeReadContext {
            draft_path: &draft.draft_path,
            retry_due: retry_due_before_read,
            retry_pending: draft.retry_at.is_some(),
            pending_bytes: draft.pending_bytes.as_deref(),
        });
    }
    let bytes = std::fs::read(&draft.draft_path).ok();
    let after = hooks.now();
    check_draft_bytes(
        draft,
        ReadSample {
            bytes,
            before,
            after,
        },
        force_immediate,
        event_tx,
        in_flight_events,
    );
    #[cfg(test)]
    if let Some(on_after_check) = hooks.after_check.as_mut() {
        on_after_check(CheckSnapshot {
            draft_path: &draft.draft_path,
            retry_due_before_read,
            retry_pending: draft.retry_at.is_some(),
            stable_pending: draft.stable_at.is_some(),
            pending_bytes: draft.pending_bytes.as_deref(),
            merging: draft.merging,
        });
    }
}

fn check_draft_bytes(
    draft: &mut WatchedDraft,
    sample: ReadSample,
    force_immediate: bool,
    event_tx: &Sender<DraftWatchEvent>,
    in_flight_events: &Arc<AtomicUsize>,
) {
    if draft.merging {
        return;
    }
    if draft.retry_at.is_some_and(|at| sample.before >= at) {
        draft.retry_at = None;
        draft.last_attempted_bytes = None;
    }
    let Some(bytes) = sample.bytes else {
        draft.pending_bytes = None;
        draft.stable_at = None;
        return;
    };
    if bytes.is_empty() || bytes.iter().all(|b| b.is_ascii_whitespace()) {
        draft.pending_bytes = None;
        draft.stable_at = None;
        return;
    }
    if bytes == draft.last_merged_bytes {
        draft.pending_bytes = None;
        draft.stable_at = None;
        draft.retry_at = None;
        draft.last_attempted_bytes = None;
        return;
    }
    if !force_immediate && draft.last_attempted_bytes.as_ref() == Some(&bytes) {
        draft.pending_bytes = None;
        draft.stable_at = None;
        return;
    }
    let ready = force_immediate
        || (draft.pending_bytes.as_ref() == Some(&bytes)
            && draft.stable_at.is_some_and(|at| sample.before >= at));
    if ready {
        draft.pending_bytes = None;
        draft.stable_at = None;
        draft.retry_at = None;
        draft.last_attempted_bytes = Some(bytes.clone());
        in_flight_events.fetch_add(1, Ordering::SeqCst);
        match String::from_utf8(bytes) {
            Ok(edited) => {
                draft.merging = true;
                let _ = event_tx.send_blocking(DraftWatchEvent::ReadyToMerge {
                    draft_path: draft.draft_path.clone(),
                    project_id: draft.project_id.clone(),
                    uid: draft.uid.clone(),
                    edited,
                });
            }
            Err(_) => {
                let _ = event_tx.send_blocking(DraftWatchEvent::InvalidUtf8 {
                    draft_path: draft.draft_path.clone(),
                    project_id: draft.project_id.clone(),
                    uid: draft.uid.clone(),
                });
            }
        }
    } else if draft.pending_bytes.as_ref() != Some(&bytes) {
        draft.pending_bytes = Some(bytes);
        draft.stable_at = Some(sample.after + STABILITY_DEBOUNCE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn test_draft(path: &Path, base: &[u8]) -> WatchedDraft {
        WatchedDraft {
            draft_path: path.to_path_buf(),
            project_id: "md".into(),
            uid: "u1".into(),
            dir: path.parent().unwrap().to_path_buf(),
            last_merged_bytes: base.to_vec(),
            last_attempted_bytes: None,
            pending_bytes: None,
            stable_at: None,
            retry_at: None,
            merging: false,
        }
    }

    fn check_draft(
        draft: &mut WatchedDraft,
        now: Instant,
        force_immediate: bool,
        event_tx: &Sender<DraftWatchEvent>,
        in_flight_events: &Arc<AtomicUsize>,
    ) {
        let bytes = std::fs::read(&draft.draft_path).ok();
        check_draft_bytes(
            draft,
            ReadSample {
                bytes,
                before: now,
                after: now,
            },
            force_immediate,
            event_tx,
            in_flight_events,
        );
    }

    #[test]
    fn check_draft_normal_save_waits_for_stability_debounce() {
        let dir = tempfile::tempdir().unwrap();
        let draft_path = dir.path().join("draft.md");
        let base = b"---\nkey: T-1\n---\n\nbase\n";
        let half = b"---\nkey: T-1\n";
        let saved = b"---\nkey: T-1\n---\n\nsaved\n";
        std::fs::write(&draft_path, base).unwrap();

        let (tx, rx) = async_channel::unbounded();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let mut draft = test_draft(&draft_path, base);
        let t0 = Instant::now();

        std::fs::write(&draft_path, half).unwrap();
        check_draft(&mut draft, t0, false, &tx, &in_flight);
        assert_eq!(rx.try_recv().ok(), None);

        check_draft(
            &mut draft,
            t0 + Duration::from_millis(60),
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(rx.try_recv().ok(), None);

        std::fs::write(&draft_path, saved).unwrap();
        let t_saved = t0 + Duration::from_millis(60);
        check_draft(&mut draft, t_saved, false, &tx, &in_flight);
        assert_eq!(rx.try_recv().ok(), None);

        check_draft(
            &mut draft,
            t_saved + STABILITY_DEBOUNCE - Duration::from_millis(1),
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(rx.try_recv().ok(), None);

        check_draft(
            &mut draft,
            t_saved + STABILITY_DEBOUNCE,
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(
            rx.try_recv().ok(),
            Some(DraftWatchEvent::ReadyToMerge {
                draft_path: draft_path.clone(),
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(saved.to_vec()).unwrap(),
            })
        );
        assert_eq!(in_flight.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn check_draft_retry_waits_for_quiet_file_for_changed_and_unchanged_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let draft_path = dir.path().join("draft.md");
        let base = b"---\nkey: T-1\n---\n\nbase\n";
        let first = b"---\nkey: T-1\n---\n\nfirst\n";
        let half = b"---\nkey: T-1\n";
        let second = b"---\nkey: T-1\n---\n\nsecond\n";
        std::fs::write(&draft_path, first).unwrap();

        let (tx, rx) = async_channel::unbounded();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let mut draft = test_draft(&draft_path, base);
        let t0 = Instant::now();

        draft.last_attempted_bytes = Some(first.to_vec());
        draft.retry_at = Some(t0 + Duration::from_millis(50));

        std::fs::write(&draft_path, half).unwrap();
        let t_before_retry = t0 + Duration::from_millis(10);
        check_draft(&mut draft, t_before_retry, false, &tx, &in_flight);
        assert_eq!(rx.try_recv().ok(), None);
        assert_eq!(draft.retry_at, Some(t0 + Duration::from_millis(50)));
        assert_eq!(draft.pending_bytes.as_deref(), Some(half.as_slice()));
        assert_eq!(draft.stable_at, Some(t_before_retry + STABILITY_DEBOUNCE));

        let t_retry = t0 + Duration::from_millis(50);
        check_draft(&mut draft, t_retry, false, &tx, &in_flight);
        assert_eq!(rx.try_recv().ok(), None);
        assert_eq!(draft.retry_at, None);
        assert_eq!(draft.last_attempted_bytes, None);
        assert_eq!(draft.stable_at, Some(t_before_retry + STABILITY_DEBOUNCE));

        check_draft(
            &mut draft,
            t_before_retry + STABILITY_DEBOUNCE - Duration::from_millis(1),
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(rx.try_recv().ok(), None);

        std::fs::write(&draft_path, second).unwrap();
        let t_second = t_before_retry + STABILITY_DEBOUNCE - Duration::from_millis(1);
        check_draft(&mut draft, t_second, false, &tx, &in_flight);
        assert_eq!(rx.try_recv().ok(), None);

        check_draft(
            &mut draft,
            t_second + STABILITY_DEBOUNCE,
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(
            rx.try_recv().ok(),
            Some(DraftWatchEvent::ReadyToMerge {
                draft_path: draft_path.clone(),
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(second.to_vec()).unwrap(),
            })
        );

        draft.merging = false;
        let t_retry_at_half = t_second + Duration::from_secs(1);
        draft.retry_at = Some(t_retry_at_half);
        std::fs::write(&draft_path, half).unwrap();
        check_draft(&mut draft, t_retry_at_half, false, &tx, &in_flight);
        assert_eq!(rx.try_recv().ok(), None);
        assert_eq!(draft.retry_at, None);
        assert_eq!(draft.last_attempted_bytes, None);

        std::fs::write(&draft_path, second).unwrap();
        let t_second2 = t_retry_at_half + Duration::from_millis(40);
        check_draft(&mut draft, t_second2, false, &tx, &in_flight);
        assert_eq!(rx.try_recv().ok(), None);

        check_draft(
            &mut draft,
            t_second2 + STABILITY_DEBOUNCE,
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(
            rx.try_recv().ok(),
            Some(DraftWatchEvent::ReadyToMerge {
                draft_path: draft_path.clone(),
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(second.to_vec()).unwrap(),
            })
        );

        draft.merging = false;
        let t_retry2 = t_second2 + Duration::from_secs(1);
        draft.retry_at = Some(t_retry2);
        check_draft(&mut draft, t_retry2, false, &tx, &in_flight);
        assert_eq!(rx.try_recv().ok(), None);

        check_draft(
            &mut draft,
            t_retry2 + STABILITY_DEBOUNCE - Duration::from_millis(1),
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(rx.try_recv().ok(), None);

        check_draft(
            &mut draft,
            t_retry2 + STABILITY_DEBOUNCE,
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(
            rx.try_recv().ok(),
            Some(DraftWatchEvent::ReadyToMerge {
                draft_path: draft_path.clone(),
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(second.to_vec()).unwrap(),
            })
        );

        draft.merging = false;
        let t_retry3 = t_retry2 + Duration::from_secs(1);
        draft.retry_at = Some(t_retry3);
        std::fs::remove_file(&draft_path).unwrap();
        check_draft(&mut draft, t_retry3, false, &tx, &in_flight);
        assert_eq!(rx.try_recv().ok(), None);

        std::fs::write(&draft_path, second).unwrap();
        let t_back = t_retry3 + Duration::from_millis(20);
        check_draft(&mut draft, t_back, false, &tx, &in_flight);
        assert_eq!(rx.try_recv().ok(), None);

        check_draft(
            &mut draft,
            t_back + STABILITY_DEBOUNCE,
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(
            rx.try_recv().ok(),
            Some(DraftWatchEvent::ReadyToMerge {
                draft_path: draft_path.clone(),
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(second.to_vec()).unwrap(),
            })
        );

        draft.merging = false;
        let t_failed = t_back + Duration::from_secs(1);
        check_draft(&mut draft, t_failed, false, &tx, &in_flight);
        assert_eq!(rx.try_recv().ok(), None);

        check_draft(&mut draft, t_failed, true, &tx, &in_flight);
        assert_eq!(
            rx.try_recv().ok(),
            Some(DraftWatchEvent::ReadyToMerge {
                draft_path,
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(second.to_vec()).unwrap(),
            })
        );
    }

    #[test]
    fn check_draft_bytes_anchors_debounce_to_after_read_and_checks_before_read() {
        let dir = tempfile::tempdir().unwrap();
        let draft_path = dir.path().join("draft.md");
        let base = b"---\nkey: T-1\n---\n\nbase\n";
        let half = b"---\nkey: T-1\n";

        let (tx, rx) = async_channel::unbounded();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let mut draft = test_draft(&draft_path, base);
        let t0 = Instant::now();
        let t_after_stall = t0 + STABILITY_DEBOUNCE + Duration::from_millis(30);

        check_draft_bytes(
            &mut draft,
            ReadSample {
                bytes: Some(half.to_vec()),
                before: t0,
                after: t_after_stall,
            },
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(rx.try_recv().ok(), None);
        assert_eq!(draft.stable_at, Some(t_after_stall + STABILITY_DEBOUNCE));

        check_draft_bytes(
            &mut draft,
            ReadSample {
                bytes: Some(half.to_vec()),
                before: t_after_stall,
                after: t_after_stall,
            },
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(rx.try_recv().ok(), None);

        check_draft_bytes(
            &mut draft,
            ReadSample {
                bytes: Some(half.to_vec()),
                before: t_after_stall + STABILITY_DEBOUNCE - Duration::from_millis(1),
                after: t_after_stall + STABILITY_DEBOUNCE + Duration::from_millis(10),
            },
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(rx.try_recv().ok(), None);

        check_draft_bytes(
            &mut draft,
            ReadSample {
                bytes: Some(half.to_vec()),
                before: t_after_stall + STABILITY_DEBOUNCE,
                after: t_after_stall + STABILITY_DEBOUNCE,
            },
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(
            rx.try_recv().ok(),
            Some(DraftWatchEvent::ReadyToMerge {
                draft_path: draft_path.clone(),
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(half.to_vec()).unwrap(),
            })
        );

        draft.merging = false;
        let t_retry = t_after_stall + Duration::from_secs(1);
        draft.retry_at = Some(t_retry);
        check_draft_bytes(
            &mut draft,
            ReadSample {
                bytes: Some(half.to_vec()),
                before: t_retry - Duration::from_millis(1),
                after: t_retry + Duration::from_millis(10),
            },
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(rx.try_recv().ok(), None);
        assert_eq!(draft.retry_at, Some(t_retry));
        assert_eq!(draft.last_attempted_bytes.as_deref(), Some(half.as_slice()));

        check_draft_bytes(
            &mut draft,
            ReadSample {
                bytes: Some(half.to_vec()),
                before: t_retry,
                after: t_retry + Duration::from_millis(5),
            },
            false,
            &tx,
            &in_flight,
        );
        assert_eq!(rx.try_recv().ok(), None);
        assert_eq!(draft.retry_at, None);
        assert_eq!(draft.last_attempted_bytes, None);
        assert_eq!(
            draft.stable_at,
            Some(t_retry + Duration::from_millis(5) + STABILITY_DEBOUNCE)
        );
    }

    fn recv_event_within(
        events: &Receiver<DraftWatchEvent>,
        timeout: Duration,
        context: &str,
    ) -> DraftWatchEvent {
        let deadline = Instant::now() + timeout;
        loop {
            match events.try_recv() {
                Ok(ev) => return ev,
                Err(async_channel::TryRecvError::Empty) => {}
                Err(async_channel::TryRecvError::Closed) => {
                    panic!("watcher channel closed while waiting for {context}");
                }
            }
            assert!(Instant::now() < deadline, "timed out waiting for {context}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[derive(Debug, Default)]
    struct RecordedCheck {
        retry_pending: bool,
        stable_pending: bool,
        pending_bytes: Option<Vec<u8>>,
        merging: bool,
    }

    #[test]
    fn retry_waits_for_stability_when_half_written_bytes_arrive_at_retry_time() {
        let dir = tempfile::tempdir().unwrap();
        let draft_path = dir.path().join("draft.md");
        let base = b"---\nkey: T-1\n---\n\nbase\n";
        let first = b"---\nkey: T-1\n---\n\nfirst\n";
        let half = b"---\nkey: T-1\n";
        let second = b"---\nkey: T-1\n---\n\nsecond\n";
        std::fs::write(&draft_path, base).unwrap();

        #[derive(Default)]
        struct Interleaving {
            phase: u8,
            at_retry: Option<RecordedCheck>,
            second_written_at: Option<Instant>,
        }

        let state = Arc::new(Mutex::new(Interleaving::default()));
        let before_state = Arc::clone(&state);
        let after_state = Arc::clone(&state);
        let mut watcher = DraftWatcher::new_with_hooks(move |_| TestHooks {
            before_read: Some(Box::new(move |ctx| {
                let mut guard = before_state.lock().unwrap();
                if guard.phase == 0 && ctx.retry_due {
                    std::fs::write(ctx.draft_path, half).unwrap();
                    guard.phase = 1;
                }
            })),
            after_check: Some(Box::new(move |snap| {
                let mut guard = after_state.lock().unwrap();
                if guard.phase == 1 && snap.retry_due_before_read {
                    guard.at_retry = Some(RecordedCheck {
                        retry_pending: snap.retry_pending,
                        stable_pending: snap.stable_pending,
                        pending_bytes: snap.pending_bytes.map(ToOwned::to_owned),
                        merging: snap.merging,
                    });
                    guard.second_written_at = Some(Instant::now());
                    std::fs::write(snap.draft_path, second).unwrap();
                    guard.phase = 2;
                }
            })),
            clock: None,
        });
        let events = watcher.events();
        watcher.watch(
            draft_path.clone(),
            "md".into(),
            "u1".into(),
            dir.path().to_path_buf(),
            base.to_vec(),
        );

        std::fs::write(&draft_path, first).unwrap();
        let first_ev = recv_event_within(&events, Duration::from_secs(5), "initial ReadyToMerge");
        assert_eq!(
            first_ev,
            DraftWatchEvent::ReadyToMerge {
                draft_path: draft_path.clone(),
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(first.to_vec()).unwrap(),
            }
        );
        watcher.ack_event();

        watcher.finish_merge(&draft_path, MergeOutcome::RetryPending);
        watcher.schedule_retry(&draft_path, Duration::from_millis(20));

        let second_ev = recv_event_within(&events, Duration::from_secs(5), "settled edit");
        let received_at = Instant::now();
        assert_eq!(
            second_ev,
            DraftWatchEvent::ReadyToMerge {
                draft_path: draft_path.clone(),
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(second.to_vec()).unwrap(),
            }
        );
        watcher.ack_event();

        let guard = state.lock().unwrap();
        assert_eq!(guard.phase, 2);
        let at_retry = guard.at_retry.as_ref().expect("retry check must run");
        assert!(!at_retry.retry_pending);
        assert!(at_retry.stable_pending);
        assert_eq!(at_retry.pending_bytes.as_deref(), Some(half.as_slice()));
        assert!(!at_retry.merging);
        assert!(
            received_at.saturating_duration_since(guard.second_written_at.unwrap())
                >= STABILITY_DEBOUNCE
        );
    }

    #[test]
    fn retry_waits_for_stability_when_half_written_bytes_arrive_before_retry_time() {
        let dir = tempfile::tempdir().unwrap();
        let draft_path = dir.path().join("draft.md");
        let base = b"---\nkey: T-1\n---\n\nbase\n";
        let first = b"---\nkey: T-1\n---\n\nfirst\n";
        let half = b"---\nkey: T-1\n";
        let second = b"---\nkey: T-1\n---\n\nsecond\n";
        std::fs::write(&draft_path, base).unwrap();

        #[derive(Default)]
        struct Interleaving {
            phase: u8,
            before_retry: Option<RecordedCheck>,
            at_retry: Option<RecordedCheck>,
            second_written_at: Option<Instant>,
        }

        let state = Arc::new(Mutex::new(Interleaving::default()));
        let clock: FrozenClock = Arc::new(Mutex::new(None));
        let before_state = Arc::clone(&state);
        let after_state = Arc::clone(&state);
        let before_clock = Arc::clone(&clock);
        let after_clock = Arc::clone(&clock);
        let mut watcher = DraftWatcher::new_with_hooks(move |retry_sender| TestHooks {
            before_read: Some(Box::new(move |ctx| {
                let mut guard = before_state.lock().unwrap();
                if guard.phase == 0 && ctx.retry_pending && !ctx.retry_due {
                    *before_clock.lock().unwrap() = Some(Instant::now());
                    std::fs::write(ctx.draft_path, half).unwrap();
                    guard.phase = 1;
                }
            })),
            after_check: Some(Box::new(move |snap| {
                let mut guard = after_state.lock().unwrap();
                if guard.phase == 1 {
                    guard.before_retry = Some(RecordedCheck {
                        retry_pending: snap.retry_pending,
                        stable_pending: snap.stable_pending,
                        pending_bytes: snap.pending_bytes.map(ToOwned::to_owned),
                        merging: snap.merging,
                    });
                    guard.phase = 2;
                    retry_sender.schedule_retry(snap.draft_path, Duration::ZERO);
                } else if guard.phase == 2 && snap.retry_due_before_read {
                    guard.at_retry = Some(RecordedCheck {
                        retry_pending: snap.retry_pending,
                        stable_pending: snap.stable_pending,
                        pending_bytes: snap.pending_bytes.map(ToOwned::to_owned),
                        merging: snap.merging,
                    });
                    *after_clock.lock().unwrap() = None;
                    guard.second_written_at = Some(Instant::now());
                    std::fs::write(snap.draft_path, second).unwrap();
                    guard.phase = 3;
                }
            })),
            clock: Some(clock),
        });
        let events = watcher.events();
        watcher.watch(
            draft_path.clone(),
            "md".into(),
            "u1".into(),
            dir.path().to_path_buf(),
            base.to_vec(),
        );

        std::fs::write(&draft_path, first).unwrap();
        let first_ev = recv_event_within(&events, Duration::from_secs(5), "initial ReadyToMerge");
        assert_eq!(
            first_ev,
            DraftWatchEvent::ReadyToMerge {
                draft_path: draft_path.clone(),
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(first.to_vec()).unwrap(),
            }
        );
        watcher.ack_event();

        watcher.finish_merge(&draft_path, MergeOutcome::RetryPending);
        watcher.schedule_retry(&draft_path, Duration::from_secs(60));

        let second_ev = recv_event_within(&events, Duration::from_secs(5), "settled edit");
        let received_at = Instant::now();
        assert_eq!(
            second_ev,
            DraftWatchEvent::ReadyToMerge {
                draft_path: draft_path.clone(),
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(second.to_vec()).unwrap(),
            }
        );
        watcher.ack_event();

        let guard = state.lock().unwrap();
        assert_eq!(guard.phase, 3);
        let before_retry = guard
            .before_retry
            .as_ref()
            .expect("before-retry check must run");
        assert!(before_retry.retry_pending);
        assert!(before_retry.stable_pending);
        assert_eq!(before_retry.pending_bytes.as_deref(), Some(half.as_slice()));
        assert!(!before_retry.merging);
        let at_retry = guard.at_retry.as_ref().expect("at-retry check must run");
        assert!(!at_retry.retry_pending);
        assert!(at_retry.stable_pending);
        assert_eq!(at_retry.pending_bytes.as_deref(), Some(half.as_slice()));
        assert!(!at_retry.merging);
        assert!(
            received_at.saturating_duration_since(guard.second_written_at.unwrap())
                >= STABILITY_DEBOUNCE
        );
    }

    #[test]
    fn pre_read_stall_does_not_shorten_quiet_interval() {
        let dir = tempfile::tempdir().unwrap();
        let draft_path = dir.path().join("draft.md");
        let base = b"---\nkey: T-1\n---\n\nbase\n";
        let half = b"---\nkey: T-1\n";
        std::fs::write(&draft_path, base).unwrap();

        let written_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let hook_written_at = Arc::clone(&written_at);
        let mut watcher = DraftWatcher::new_with_hooks(move |_| TestHooks {
            before_read: Some(Box::new(move |ctx| {
                let mut guard = hook_written_at.lock().unwrap();
                if guard.is_none() && ctx.pending_bytes.is_none() {
                    std::thread::sleep(STABILITY_DEBOUNCE + Duration::from_millis(30));
                    *guard = Some(Instant::now());
                    std::fs::write(ctx.draft_path, half).unwrap();
                }
            })),
            after_check: None,
            clock: None,
        });
        let events = watcher.events();
        watcher.watch(
            draft_path.clone(),
            "md".into(),
            "u1".into(),
            dir.path().to_path_buf(),
            base.to_vec(),
        );

        let ev = recv_event_within(&events, Duration::from_secs(5), "stalled draft settle");
        let received_at = Instant::now();
        assert_eq!(
            ev,
            DraftWatchEvent::ReadyToMerge {
                draft_path,
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(half.to_vec()).unwrap(),
            }
        );
        watcher.ack_event();

        let started_at = written_at
            .lock()
            .unwrap()
            .expect("pre-read stall hook must run");
        assert!(received_at.saturating_duration_since(started_at) >= STABILITY_DEBOUNCE);
    }

    #[test]
    fn retry_re_emits_stable_failed_save() {
        let dir = tempfile::tempdir().unwrap();
        let draft_path = dir.path().join("draft.md");
        let base = b"---\nkey: T-1\n---\n\nbase\n";
        let first = b"---\nkey: T-1\n---\n\nfirst\n";
        std::fs::write(&draft_path, base).unwrap();

        let mut watcher = DraftWatcher::new();
        let events = watcher.events();
        watcher.watch(
            draft_path.clone(),
            "md".into(),
            "u1".into(),
            dir.path().to_path_buf(),
            base.to_vec(),
        );

        std::fs::write(&draft_path, first).unwrap();
        let first_ev = recv_event_within(&events, Duration::from_secs(5), "initial ReadyToMerge");
        assert!(matches!(first_ev, DraftWatchEvent::ReadyToMerge { .. }));
        watcher.ack_event();

        let retry_delay = Duration::from_millis(40);
        let retry_scheduled_at = Instant::now();
        watcher.finish_merge(&draft_path, MergeOutcome::RetryPending);
        watcher.schedule_retry(&draft_path, retry_delay);

        let retried = recv_event_within(&events, Duration::from_secs(5), "retry");
        let received_at = Instant::now();
        assert_eq!(
            retried,
            DraftWatchEvent::ReadyToMerge {
                draft_path: draft_path.clone(),
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(first.to_vec()).unwrap(),
            }
        );
        assert!(
            received_at.saturating_duration_since(retry_scheduled_at)
                >= retry_delay + STABILITY_DEBOUNCE
        );
        watcher.ack_event();
    }

    #[test]
    fn flush_all_sync_emits_pending_and_failed_save_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let draft_path = dir.path().join("draft.md");
        let base = b"---\nkey: T-1\n---\n\nbase\n";
        let first = b"---\nkey: T-1\n---\n\nfirst\n";
        std::fs::write(&draft_path, base).unwrap();

        let mut watcher = DraftWatcher::new();
        let events = watcher.events();
        watcher.watch(
            draft_path.clone(),
            "md".into(),
            "u1".into(),
            dir.path().to_path_buf(),
            base.to_vec(),
        );

        std::fs::write(&draft_path, first).unwrap();
        watcher.flush_all_sync();
        assert_eq!(
            events.try_recv().ok(),
            Some(DraftWatchEvent::ReadyToMerge {
                draft_path: draft_path.clone(),
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(first.to_vec()).unwrap(),
            })
        );
        watcher.ack_event();

        watcher.finish_merge(&draft_path, MergeOutcome::Failed);
        watcher.flush_all_sync();
        assert_eq!(
            events.try_recv().ok(),
            Some(DraftWatchEvent::ReadyToMerge {
                draft_path,
                project_id: "md".into(),
                uid: "u1".into(),
                edited: String::from_utf8(first.to_vec()).unwrap(),
            })
        );
        watcher.ack_event();
    }
}
