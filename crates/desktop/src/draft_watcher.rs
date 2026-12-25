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

pub struct DraftWatcher {
    msg_tx: mpsc::Sender<DraftWatchMsg>,
    event_rx: Receiver<DraftWatchEvent>,
    in_flight_events: Arc<AtomicUsize>,
    _watcher: Option<Box<dyn Watcher + Send>>,
    thread: Option<JoinHandle<()>>,
}

impl DraftWatcher {
    pub fn new() -> Self {
        let (msg_tx, msg_rx) = mpsc::channel();
        let (event_tx, event_rx) = async_channel::unbounded();
        let in_flight_events = Arc::new(AtomicUsize::new(0));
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
            .spawn(move || run_loop(msg_rx, event_tx, thread_in_flight))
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
) {
    let mut watched: HashMap<PathBuf, WatchedDraft> = HashMap::new();
    loop {
        let next_wait = if watched.is_empty() {
            None
        } else {
            let now = Instant::now();
            let next_deadline = watched
                .values()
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

        let now = Instant::now();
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
                                check_draft(draft, now, false, &event_tx, &in_flight_events);
                            }
                            MergeOutcome::RetryPending | MergeOutcome::Failed => {}
                        }
                    }
                }
                DraftWatchMsg::Retry { draft_path, delay } => {
                    if let Some(draft) = watched.get_mut(&draft_path) {
                        draft.retry_at = Some(now + delay);
                    }
                }
                DraftWatchMsg::FlushAll(reply_tx) => {
                    for draft in watched.values_mut() {
                        check_draft(draft, now, true, &event_tx, &in_flight_events);
                    }
                    let _ = reply_tx.send(());
                }
                DraftWatchMsg::FsEvent(event) => {
                    for draft in watched.values_mut() {
                        if event.paths.iter().any(|p| {
                            p == &draft.draft_path || p == &draft.dir || p.starts_with(&draft.dir)
                        }) {
                            check_draft(draft, now, false, &event_tx, &in_flight_events);
                        }
                    }
                }
                DraftWatchMsg::FsError => {}
                DraftWatchMsg::Stop => break,
            }
        } else {
            for draft in watched.values_mut() {
                let retry_due = draft.retry_at.is_some_and(|at| now >= at);
                if retry_due {
                    draft.retry_at = None;
                }
                check_draft(draft, now, retry_due, &event_tx, &in_flight_events);
            }
        }
    }
}

fn check_draft(
    draft: &mut WatchedDraft,
    now: Instant,
    force_immediate: bool,
    event_tx: &Sender<DraftWatchEvent>,
    in_flight_events: &Arc<AtomicUsize>,
) {
    if draft.merging {
        return;
    }
    let Ok(bytes) = std::fs::read(&draft.draft_path) else {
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
            && draft.stable_at.is_some_and(|at| now >= at));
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
        draft.stable_at = Some(now + STABILITY_DEBOUNCE);
    }
}
