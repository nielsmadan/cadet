use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use cadet_app::{Draft, GRACE_MS, TaskChanges};
use cadet_core::{Capability, FieldValue, Priority, TaskText};
use cadet_registry::BackendKind;
use gpui::{
    AnyElement, AnyWindowHandle, App, AppContext as _, AsyncWindowContext, Bounds, Context,
    CursorStyle, Entity, EntityId, FocusHandle, Focusable, FontWeight, InteractiveElement as _,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement as _,
    Render, Role, ScrollHandle, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    TitlebarOptions, WeakEntity, WeakFocusHandle, Window, WindowBounds, WindowOptions, accesskit,
    div, prelude::FluentBuilder as _, px, size,
};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::{Root, TitleBar, WindowExt as _, h_flex, v_flex};
use gpui_shortcutkit::action::ShortcutAction as _;
use gpui_shortcutkit::{ActiveContextGuard, ShortcutHintOverlay, ShortcutHost};

use crate::DesktopConfig;
use crate::assets::LOGO_PATH;
use crate::db_stamp::DbStamp;
use crate::draft_watcher::{DraftWatchEvent, DraftWatcher, MergeOutcome};
use crate::list_items::{ListChange, field_choices};
use crate::markdown_stamp::MarkdownStamp;
use crate::prefs::{
    DEFAULT_SIDEBAR_WIDTH, DesktopPrefs, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH, ThemeMode,
    clamp_sidebar_width,
};
use crate::remote::{RemoteProblem, SaveClaim, SourceForm};
use crate::service::{
    CadetService, CadetWorker, CreateDraft, ExternalMergeError, PreparedExternalEdit,
    ProjectSnapshot, ServiceError, SourceLoad, TagChange, TaskRef, UndoAnswer, UndoOutcome,
    UndoQuestion, WorkerCommand, WorkerEnqueue, WorkerEvent, needed_edit, now_ms, today_local,
};
use crate::shortcuts::{
    AppAction, CTX_APP, CTX_DETAIL, CTX_LIST, CommandContext, DetailAction, GlobalAction,
    ListAction, SecondaryWindowSlot, SettingsCallbacks, SettingsData, SettingsTarget,
    SettingsWindow, SettingsWindowController, ShortcutRuntime, WindowCommand,
    build_shortcut_registry,
};
use crate::state::{AppModel, NavTarget, Route, SmartView, allowed_transitions};
use crate::task_sync::{RetryTargets, TaskSync};
use crate::theme::{CadetPalette, apply_theme};
use crate::views::a11y::{
    CADET_CONTROL_CONTEXT, accessible_button, accessible_disclosure, init_tab_textarea_keybindings,
    is_cadet_control_context, live_alert, live_status,
};
use crate::views::create::{
    CreateContext, CreateProjectOption, QuickCreateView, open_quick_create_modal,
};
use crate::views::detail::{
    CustomFieldEditor, DetailEditorState, DetailInputSnapshot, DetailViewProps, ExternalConflict,
    PendingDetailSave, PendingKeepMine, detail_prerequisite_candidates, open_enum_picker,
    open_prerequisite_picker, render_detail_view,
};
use crate::views::glyphs::{kbd_hint, svg_icon};
use crate::views::leave::{Leave, LeaveAnswer, LeaveDialog, LeaveStep, open_leave_dialog};
use crate::views::list::{
    ListViewProps, banner_box, render_list_view, render_remote_notice, selected_child_index,
};
use crate::views::list_settings::ListSettings;
use crate::views::sidebar::{SidebarProps, render_sidebar};
use crate::views::sources::{SourceActions, SourceList, SourceProjectInfo, SourcesView};
use crate::views::triage::{
    CloseDialogFn, DeleteConfirmView, TriageContext, open_delete_confirm, open_due_picker,
    open_priority_picker, open_state_picker, open_tag_picker, open_terminal_state_picker,
};
use crate::views::undo::{UndoDialog, open_undo_dialog, undone_message};
use crate::watcher::ProjectWatcher;

mod task_mutations;

const TOAST_DURATION: Duration = Duration::from_secs(4);
const LEAVE_TICK: Duration = Duration::from_millis(400);
const SETTINGS_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const SOURCE_INTERVAL: Duration = Duration::from_secs(60);
const SOURCE_FOCUS_AGE: Duration = Duration::from_secs(10);
const LOCK_BUSY_NOTIFY_AFTER: Duration = Duration::from_secs(10);
const MAX_LOCK_RETRY_DELAY: Duration = Duration::from_secs(5);
const PROJECT_LOCK_RETRY_BASE: Duration = Duration::from_secs(1);
const SIDEBAR_RESIZE_STEP: f32 = 16.0;
const PROJECT_LOCK_RETRY_MAX: Duration = Duration::from_secs(30);
const DB_CHECK_INTERVAL: Duration = Duration::from_secs(2);
pub const MARKDOWN_FALLBACK_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy)]
struct LockRetryEntry {
    attempts: u32,
    next_at: Option<Instant>,
}

struct MarkdownCheckTarget {
    project_id: String,
    epoch: u64,
    root: PathBuf,
    prev_stamp: Option<Arc<MarkdownStamp>>,
    known_rel_paths: Arc<HashSet<PathBuf>>,
    dirty_on_any_change: bool,
}

fn relative_known_paths(root: &Path, known_paths: &HashSet<PathBuf>) -> Arc<HashSet<PathBuf>> {
    let rels = known_paths
        .iter()
        .filter_map(|p| p.strip_prefix(root).ok().map(Path::to_path_buf))
        .collect();
    Arc::new(rels)
}

struct ActiveExternalEdit {
    project_id: String,
    uid: String,
    original: TaskText,
    use_memory_base: bool,
    draft: Draft,
    lock_retries: u32,
    lock_retry_started_at: Option<Instant>,
    lock_retry_notified: bool,
    last_retry_text: Option<String>,
}

impl ActiveExternalEdit {
    fn reset_lock_retry(&mut self) {
        self.lock_retries = 0;
        self.lock_retry_started_at = None;
        self.lock_retry_notified = false;
        self.last_retry_text = None;
    }

    fn prepare_retry(&mut self, edited: &str) {
        if self.last_retry_text.as_deref() != Some(edited) {
            self.lock_retries = 0;
            self.lock_retry_started_at = None;
            self.lock_retry_notified = false;
            self.last_retry_text = Some(edited.to_string());
        }
    }

    fn next_lock_delay(&mut self, notify_after: Duration) -> (Duration, bool) {
        let started = *self.lock_retry_started_at.get_or_insert_with(Instant::now);
        let delay = Duration::from_millis(200u64.saturating_mul(1u64 << self.lock_retries.min(5)))
            .min(MAX_LOCK_RETRY_DELAY);
        self.lock_retries = self.lock_retries.saturating_add(1);
        let notify = !self.lock_retry_notified && started.elapsed() >= notify_after;
        if notify {
            self.lock_retry_notified = true;
        }
        (delay, notify)
    }
}

struct ExternalEditStore {
    draft_watcher: DraftWatcher,
    edits: HashMap<PathBuf, ActiveExternalEdit>,
    window_merging: HashSet<PathBuf>,
    headless_merges: usize,
    lock_busy_notify_after: Duration,
}

impl ExternalEditStore {
    fn new() -> Self {
        Self {
            draft_watcher: DraftWatcher::new(),
            edits: HashMap::new(),
            window_merging: HashSet::new(),
            headless_merges: 0,
            lock_busy_notify_after: LOCK_BUSY_NOTIFY_AFTER,
        }
    }

    fn recover_window_merging(&mut self) {
        let pending: Vec<PathBuf> = self.window_merging.drain().collect();
        for draft_path in pending {
            self.draft_watcher
                .finish_merge(&draft_path, MergeOutcome::RetryPending);
            self.draft_watcher
                .schedule_retry(&draft_path, Duration::from_millis(50));
        }
    }
}

#[derive(Debug, Clone)]
struct ToastState {
    message: String,
    is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DetailLoadError {
    project_id: String,
    uid: String,
    message: String,
}

impl DetailLoadError {
    fn matches(&self, project_id: &str, uid: &str) -> bool {
        self.project_id == project_id && self.uid == uid
    }
}

#[derive(Debug, Clone)]
struct PersistentAlert {
    id: u64,
    message: String,
    count: usize,
}

impl PersistentAlert {
    fn display_message(&self) -> String {
        if self.count > 1 {
            format!("{} ({}×)", self.message, self.count)
        } else {
            self.message.clone()
        }
    }
}

#[derive(Clone)]
struct ActiveQuickCreate {
    view: WeakEntity<QuickCreateView>,
    in_flight: Option<(u64, bool)>,
}

// The user asked to close or quit, and something still has to be saved or decided first.
struct Leaving {
    how: Leave,
    drops_text: bool,
    failure: Option<String>,
    dialog: Option<(Entity<LeaveDialog>, CloseDialogFn)>,
    waited: bool,
    _tick: Task<()>,
}

fn split_shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                in_token = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    current.push(c);
                }
            }
            '"' => {
                in_token = true;
                while let Some(c) = chars.next() {
                    if c == '"' {
                        break;
                    }
                    if c == '\\'
                        && let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\' | '$' | '`')
                    {
                        current.push(chars.next().unwrap());
                        continue;
                    }
                    current.push(c);
                }
            }
            '\\' => {
                in_token = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            c if c.is_whitespace() => {
                if in_token {
                    words.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            c => {
                in_token = true;
                current.push(c);
            }
        }
    }

    if in_token {
        words.push(current);
    }
    words
}

pub fn external_editor_command(
    path: &Path,
    gui_editor_env: Option<&str>,
) -> (String, Vec<OsString>) {
    let path_arg = if path.as_os_str().as_encoded_bytes().starts_with(b"-") {
        Path::new(".").join(path).into_os_string()
    } else {
        path.as_os_str().to_os_string()
    };
    if let Some(raw) = gui_editor_env.map(str::trim).filter(|s| !s.is_empty()) {
        let mut parts = split_shell_words(raw).into_iter();
        if let Some(program) = parts.next().filter(|p| !p.is_empty()) {
            let mut args: Vec<OsString> = parts.map(OsString::from).collect();
            args.push(path_arg);
            return (program, args);
        }
    }
    #[cfg(target_os = "macos")]
    let program = "open".to_string();
    #[cfg(not(target_os = "macos"))]
    let program = "xdg-open".to_string();
    (program, vec![path_arg])
}

pub fn open_in_external_editor_with_env(
    path: &Path,
    gui_editor_env: Option<&str>,
) -> Result<(), String> {
    let (program, args) = external_editor_command(path, gui_editor_env);
    let output = std::process::Command::new(&program)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|err| format!("Failed to launch `{program}`: {err}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let detail = if stderr.is_empty() {
        format!("exited with {}", output.status)
    } else {
        stderr
    };
    Err(format!("Editor `{program}` failed: {detail}"))
}

pub fn open_in_external_editor(path: &Path) -> Result<(), String> {
    let gui_editor = std::env::var("CADET_GUI_EDITOR").ok();
    open_in_external_editor_with_env(path, gui_editor.as_deref())
}

pub struct MainWindowController {
    config: DesktopConfig,
    shortcuts: Rc<ShortcutRuntime>,
    slot: Rc<RefCell<SecondaryWindowSlot>>,
    active_view: Rc<RefCell<Option<WeakEntity<CadetWindow>>>>,
    external_edits: Rc<RefCell<ExternalEditStore>>,
    pending_quick_create: Rc<Cell<bool>>,
    today_override: Cell<Option<jiff::civil::Date>>,
    _close_sub: Subscription,
    _draft_watch_task: Task<()>,
}

impl MainWindowController {
    pub fn new(config: DesktopConfig, cx: &mut App) -> Rc<Self> {
        let shortcuts = Rc::new(build_shortcut_registry(
            &config.cadet_home,
            config.enable_global_hotkeys,
            cx,
        ));
        let slot = Rc::new(RefCell::new(SecondaryWindowSlot::Closed));
        let active_view = Rc::new(RefCell::new(None::<WeakEntity<CadetWindow>>));
        let pending_quick_create = Rc::new(Cell::new(false));

        let external_edits = Rc::new(RefCell::new(ExternalEditStore::new()));
        let slot_close = Rc::clone(&slot);
        let view_close = Rc::clone(&active_view);
        let edits_close = Rc::clone(&external_edits);
        let close_sub = cx.on_window_closed(move |_, window_id| {
            let mut guard = slot_close.borrow_mut();
            if matches!(*guard, SecondaryWindowSlot::Open(h) if h.window_id() == window_id) {
                *guard = SecondaryWindowSlot::Closed;
                *view_close.borrow_mut() = None;
                edits_close.borrow_mut().recover_window_merging();
            }
        });

        let draft_watch_rx = external_edits.borrow().draft_watcher.events();
        let watch_view = Rc::clone(&active_view);
        let watch_store = Rc::clone(&external_edits);
        let watch_home = config.cadet_home.clone();
        let draft_watch_task = cx.spawn(async move |cx| {
            while let Ok(event) = draft_watch_rx.recv().await {
                let maybe_view = watch_view.borrow().as_ref().and_then(WeakEntity::upgrade);
                if let Some(view) = maybe_view {
                    view.update(cx, |this, cx| {
                        this.handle_draft_watch_event(event, cx);
                    });
                } else {
                    handle_headless_draft_event(
                        event,
                        &watch_store,
                        watch_home.clone(),
                        cx.clone(),
                    );
                }
            }
        });

        let controller = Rc::new(Self {
            config,
            shortcuts,
            slot,
            active_view,
            external_edits,
            pending_quick_create,
            today_override: Cell::new(None),
            _close_sub: close_sub,
            _draft_watch_task: draft_watch_task,
        });

        let view_source = Rc::clone(&controller.active_view);
        controller.shortcuts.set_command_source(move |query, app| {
            view_source
                .borrow()
                .as_ref()
                .and_then(WeakEntity::upgrade)
                .map(|view| {
                    view.read_with(app, |this, _| {
                        CommandContext::from_model(&this.model, query)
                    })
                })
                .unwrap_or_default()
        });

        let weak_ctrl = Rc::downgrade(&controller);
        controller.shortcuts.set_command_handler(
            move |cmd, maybe_window, app| {
                let Some(ctrl) = weak_ctrl.upgrade() else {
                    return;
                };
                if matches!(cmd, WindowCommand::Global(GlobalAction::QuickCapture)) {
                    match maybe_window {
                        Some(w) => {
                            if let Some(view) = ctrl.active_view() {
                                view.update(app, |this, cx| {
                                    this.handle_global_quick_capture(w, cx);
                                });
                            }
                        }
                        None => ctrl.trigger_quick_capture(app),
                    }
                    return;
                }
                if let Some(view) = ctrl.active_view() {
                    view.update(app, |this, cx| {
                        this.dispatch_window_command(cmd, maybe_window, cx);
                    });
                }
            },
            cx,
        );

        let view_persist = Rc::clone(&controller.active_view);
        controller
            .shortcuts
            .set_persistence_notice_handler(move |_, app| {
                if let Some(view) = view_persist.borrow().as_ref().and_then(WeakEntity::upgrade) {
                    view.update(app, |_, cx| cx.notify());
                }
            });

        let view_global = Rc::clone(&controller.active_view);
        controller
            .shortcuts
            .set_global_activator_notice_handler(move |_, app| {
                if let Some(view) = view_global.borrow().as_ref().and_then(WeakEntity::upgrade) {
                    view.update(app, |_, cx| cx.notify());
                }
            });

        controller
    }

    pub fn shortcuts(&self) -> &Rc<ShortcutRuntime> {
        &self.shortcuts
    }

    pub fn slot(&self) -> SecondaryWindowSlot {
        *self.slot.borrow()
    }

    pub fn active_view(&self) -> Option<Entity<CadetWindow>> {
        self.active_view
            .borrow()
            .as_ref()
            .and_then(WeakEntity::upgrade)
    }

    pub fn set_today_override(&self, date: Option<jiff::civil::Date>) {
        self.today_override.set(date);
    }

    pub fn open_or_focus(self: &Rc<Self>, cx: &mut App) {
        match *self.slot.borrow() {
            SecondaryWindowSlot::Opening => return,
            SecondaryWindowSlot::Open(handle) => {
                if cx.windows().contains(&handle) {
                    cx.activate(true);
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, _| {
                            window.activate_window();
                        });
                    });
                    return;
                }
                *self.slot.borrow_mut() = SecondaryWindowSlot::Closed;
                *self.active_view.borrow_mut() = None;
            }
            SecondaryWindowSlot::Closed => {}
        }

        *self.slot.borrow_mut() = SecondaryWindowSlot::Opening;
        let bounds = Bounds::centered(None, size(px(1220.0), px(760.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("Cadet".into()),
                ..TitleBar::title_bar_options()
            }),
            ..TitleBar::window_options()
        };

        let config = self.config.clone();
        let shortcuts = Rc::clone(&self.shortcuts);
        let active_view = Rc::clone(&self.active_view);
        let external_edits = Rc::clone(&self.external_edits);
        let today_override = self.today_override.get();
        let open_task = cx.open_window(options, move |window, cx| {
            let view: Entity<CadetWindow> = cx.new(|cx| {
                let mut win = CadetWindow::init_with_shortcuts(
                    config,
                    shortcuts,
                    Some(external_edits),
                    None,
                    None,
                    window,
                    cx,
                );
                if let Some(date) = today_override {
                    win.set_today_override(Some(date));
                }
                win
            });
            *active_view.borrow_mut() = Some(view.downgrade());
            window.activate_window();
            cx.new(|cx| Root::new(view, window, cx))
        });

        let slot = Rc::clone(&self.slot);
        let pending_qc = Rc::clone(&self.pending_quick_create);
        let active_view_done = Rc::clone(&self.active_view);
        cx.spawn(async move |cx| match open_task.await {
            Ok(handle) => {
                *slot.borrow_mut() = SecondaryWindowSlot::Open(handle.into());
                if pending_qc.replace(false) {
                    cx.update(|cx| {
                        cx.activate(true);
                        let _ = handle.update(cx, |root, window, cx| {
                            window.activate_window();
                            let view = root.view().clone();
                            if let Ok(cadet) = view.downcast::<CadetWindow>() {
                                cadet.update(cx, |this, cx| {
                                    this.open_quick_create(window, cx);
                                });
                            }
                        });
                    });
                }
            }
            Err(err) => {
                eprintln!("failed to open main window: {err:#}");
                *slot.borrow_mut() = SecondaryWindowSlot::Closed;
                *active_view_done.borrow_mut() = None;
                pending_qc.set(false);
            }
        })
        .detach();
    }

    pub fn trigger_quick_capture(self: &Rc<Self>, cx: &mut App) {
        cx.activate(true);
        if let SecondaryWindowSlot::Open(handle) = *self.slot.borrow()
            && cx.windows().contains(&handle)
        {
            cx.defer(move |cx| {
                let _ = handle.update(cx, |root, window, cx| {
                    if let Ok(root) = root.downcast::<Root>() {
                        let view = root.read(cx).view().clone();
                        if let Ok(cadet) = view.downcast::<CadetWindow>() {
                            cadet.update(cx, |this, cx| {
                                this.handle_global_quick_capture(window, cx);
                            });
                        }
                    }
                });
            });
            return;
        }
        self.pending_quick_create.set(true);
        self.open_or_focus(cx);
    }

    // Asks first when the main window would lose something.
    pub fn close_active_window(&self, cx: &mut App) {
        let Some(active) = cx.active_window() else {
            return;
        };
        if matches!(*self.slot.borrow(), SecondaryWindowSlot::Open(main) if main == active) {
            self.with_main_window(cx, |this, window, cx| {
                this.leave(Leave::CloseWindow, window, cx);
            });
            return;
        }
        cx.defer(move |cx| {
            let _ = active.update(cx, |_, window, _| window.remove_window());
        });
    }

    pub fn quit(&self, cx: &mut App) {
        let has_main_window = matches!(*self.slot.borrow(), SecondaryWindowSlot::Open(main) if cx.windows().contains(&main));
        if has_main_window {
            self.with_main_window(cx, |this, window, cx| this.leave(Leave::Quit, window, cx));
        } else {
            self.external_edits.borrow().draft_watcher.flush_all_sync();
            let store = Rc::clone(&self.external_edits);
            let deadline = Instant::now() + Duration::from_secs(15);
            cx.spawn(async move |cx| {
                loop {
                    let pending = {
                        let s = store.borrow();
                        s.headless_merges + s.draft_watcher.in_flight_events()
                    };
                    if pending == 0 || Instant::now() >= deadline {
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        }
    }

    pub fn with_main_window(
        &self,
        cx: &mut App,
        f: impl FnOnce(&mut CadetWindow, &mut Window, &mut Context<CadetWindow>) + 'static,
    ) {
        if let SecondaryWindowSlot::Open(handle) = *self.slot.borrow()
            && cx.windows().contains(&handle)
        {
            cx.defer(move |cx| {
                let _ = handle.update(cx, |root, window, cx| {
                    if let Ok(root) = root.downcast::<Root>() {
                        let view = root.read(cx).view().clone();
                        if let Ok(cadet) = view.downcast::<CadetWindow>() {
                            cadet.update(cx, |this, cx| f(this, window, cx));
                        }
                    }
                });
            });
        }
    }
}

fn handle_headless_draft_event(
    event: DraftWatchEvent,
    store: &Rc<RefCell<ExternalEditStore>>,
    cadet_home: PathBuf,
    cx: gpui::AsyncApp,
) {
    match event {
        DraftWatchEvent::ReadyToMerge {
            draft_path,
            project_id,
            uid,
            edited,
        } => {
            let (original, use_memory_base, draft) = {
                let mut s = store.borrow_mut();
                let Some(edit) = s.edits.get_mut(&draft_path) else {
                    s.draft_watcher
                        .finish_merge(&draft_path, MergeOutcome::Failed);
                    s.draft_watcher.ack_event();
                    return;
                };
                edit.prepare_retry(&edited);
                let tuple = (
                    edit.original.clone(),
                    edit.use_memory_base,
                    edit.draft.clone(),
                );
                s.headless_merges += 1;
                tuple
            };
            let (tx, rx) = async_channel::bounded(1);
            let today = today_local();
            let merge_edited = edited.clone();
            let merge_proj = project_id.clone();
            let merge_uid = uid.clone();
            std::thread::spawn(move || {
                let service = CadetService::new(cadet_home);
                let res = service.merge_external_edit(
                    &merge_proj,
                    &merge_uid,
                    original,
                    use_memory_base,
                    &draft,
                    merge_edited,
                    today,
                );
                let _ = tx.send_blocking(res);
            });
            store.borrow().draft_watcher.ack_event();
            let store_done = Rc::clone(store);
            cx.spawn(async move |_| {
                let res = rx.recv().await;
                let mut s = store_done.borrow_mut();
                s.headless_merges = s.headless_merges.saturating_sub(1);
                match res {
                    Ok(Ok(outcome)) => {
                        if let Some(edit) = s.edits.get_mut(&draft_path) {
                            edit.original.text = outcome.new_base.clone();
                            edit.use_memory_base = outcome.base_update_failed;
                            edit.reset_lock_retry();
                        }
                        s.draft_watcher.finish_merge(
                            &draft_path,
                            MergeOutcome::Merged(outcome.new_base.into_bytes()),
                        );
                    }
                    Ok(Err(ExternalMergeError::LockBusy { .. })) => {
                        s.draft_watcher
                            .finish_merge(&draft_path, MergeOutcome::RetryPending);
                        let notify_after = s.lock_busy_notify_after;
                        if let Some(edit) = s.edits.get_mut(&draft_path) {
                            let (delay, _) = edit.next_lock_delay(notify_after);
                            s.draft_watcher.schedule_retry(&draft_path, delay);
                        }
                    }
                    Ok(Err(_)) | Err(_) => {
                        s.draft_watcher
                            .finish_merge(&draft_path, MergeOutcome::Failed);
                    }
                }
            })
            .detach();
        }
        DraftWatchEvent::InvalidUtf8 { .. } => {
            store.borrow().draft_watcher.ack_event();
        }
    }
}

struct PendingDetailReload {
    min_gen: u64,
    snapshot: Option<DetailInputSnapshot>,
}

pub struct CadetWindow {
    config: DesktopConfig,
    window_handle: AnyWindowHandle,
    prefs: DesktopPrefs,
    prefs_notice: Option<String>,
    prefs_save_dirty: bool,
    prefs_save_task: Option<Task<()>>,
    palette: CadetPalette,
    model: AppModel,
    worker: CadetWorker,
    task_sync: TaskSync,
    sync_page_open: bool,
    sync_compatibility_notices: HashSet<String>,
    watcher: Option<ProjectWatcher>,
    watcher_notice: Option<String>,
    db_check_task: Option<Task<()>>,
    db_stamps: HashMap<String, DbStamp>,
    db_stamp_epochs: HashMap<String, u64>,
    next_db_stamp_epoch: u64,
    md_check_task: Option<Task<()>>,
    md_stamps: HashMap<String, Arc<MarkdownStamp>>,
    md_known_rel_paths: HashMap<String, Arc<HashSet<PathBuf>>>,
    md_stamp_epochs: HashMap<String, u64>,
    next_md_stamp_epoch: u64,
    external_edits: Rc<RefCell<ExternalEditStore>>,
    startup_pending_edits_shown: bool,
    shortcuts: Rc<ShortcutRuntime>,
    settings_controller: SettingsWindowController,
    focus_handle: FocusHandle,
    dialog_was_open: bool,
    focus_before_dialog: Option<(Route, bool, WeakFocusHandle)>,
    search_input: Entity<InputState>,
    list_scroll_handle: ScrollHandle,
    _app_context_guard: Option<ActiveContextGuard>,
    route_context: &'static str,
    route_context_guard: Option<ActiveContextGuard>,
    detail_editor: Option<DetailEditorState>,
    detail_load_error: Option<DetailLoadError>,
    pending_detail_saves: HashMap<u64, PendingDetailSave>,
    queued_detail_save: Option<(TaskChanges, PendingDetailSave)>,
    detail_force_reload: Option<PendingDetailReload>,
    detail_min_gen: u64,
    detail_fetch_requested_gen: u64,
    detail_fetched_gen: u64,
    detail_fresh_at_gen: u64,
    remote_projects_asked: HashMap<String, (String, Instant)>,
    active_delete_dialog: Option<(u64, WeakEntity<DeleteConfirmView>)>,
    active_quick_create: Option<ActiveQuickCreate>,
    pending_quick_create_on_load: bool,
    external_editor_override: Option<Option<String>>,
    grace_deadline_ms: Option<i64>,
    grace_retry_state: HashMap<String, (i64, u32, i64)>,
    grace_task: Option<Task<()>>,
    lock_retry_base: Duration,
    lock_retry_state: HashMap<String, LockRetryEntry>,
    lock_retry_deadline: Option<Instant>,
    lock_retry_task: Option<Task<()>>,
    toast: Option<ToastState>,
    toast_task: Option<Task<()>>,
    persistent_alerts: Vec<PersistentAlert>,
    next_alert_id: u64,
    pending_create_titles: HashMap<(String, u64), String>,
    active_requests: usize,
    pending_undos: HashSet<String>,
    // The project of each, none for a change to a source.
    unanswered_writes: Vec<Option<String>>,
    // Changes to single tasks among them, apart from the saves of the open page.
    unanswered_changes: Vec<(String, String)>,
    source_saves: VecDeque<SaveClaim>,
    undo_question: Option<(Entity<UndoDialog>, CloseDialogFn)>,
    leaving: Option<Leaving>,
    was_active: bool,
    sidebar_drag: Option<(f32, f32)>,
    today_override: Option<jiff::civil::Date>,
    _tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

// `update_in` and `defer_in` take the window that drew the view last, which can be a different window.
fn update_here<R>(
    weak: &WeakEntity<CadetWindow>,
    cx: &mut AsyncWindowContext,
    update: impl FnOnce(&mut CadetWindow, &mut Window, &mut Context<CadetWindow>) -> R,
) -> Option<R> {
    cx.update(|window, cx| weak.update(cx, |this, cx| update(this, window, cx)))
        .ok()?
        .ok()
}

impl CadetWindow {
    pub fn new(config: DesktopConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_with_worker(config, None, window, cx)
    }

    pub fn new_with_worker(
        config: DesktopConfig,
        worker: Option<CadetWorker>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_worker_and_watcher(config, worker, None, window, cx)
    }

    pub fn new_with_silent_watcher(
        config: DesktopConfig,
        worker: Option<CadetWorker>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let silent = config
            .enable_watcher
            .then(|| ProjectWatcher::new_silent(crate::watcher::DEFAULT_DEBOUNCE).ok())
            .flatten();
        Self::new_with_worker_and_watcher(config, worker, silent, window, cx)
    }

    pub fn new_with_worker_and_watcher(
        config: DesktopConfig,
        worker: Option<CadetWorker>,
        watcher: Option<ProjectWatcher>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let shortcuts = Rc::new(build_shortcut_registry(
            &config.cadet_home,
            config.enable_global_hotkeys,
            cx,
        ));

        let weak_source = cx.weak_entity();
        shortcuts.set_command_source(move |query, app| {
            weak_source
                .read_with(app, |this, _| {
                    CommandContext::from_model(&this.model, query)
                })
                .unwrap_or_default()
        });

        let weak_handler = cx.weak_entity();
        shortcuts.set_command_handler(
            move |cmd, maybe_window, app| {
                let _ = weak_handler.update(app, |this, cx| {
                    this.dispatch_window_command(cmd, maybe_window, cx);
                });
            },
            cx,
        );

        let weak_persist = cx.weak_entity();
        shortcuts.set_persistence_notice_handler(move |_, app| {
            let _ = weak_persist.update(app, |_, cx| cx.notify());
        });

        let weak_global = cx.weak_entity();
        shortcuts.set_global_activator_notice_handler(move |_, app| {
            let _ = weak_global.update(app, |_, cx| cx.notify());
        });

        Self::init_with_shortcuts(config, shortcuts, None, worker, watcher, window, cx)
    }

    pub fn new_with_shortcuts(
        config: DesktopConfig,
        shortcuts: Rc<ShortcutRuntime>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::init_with_shortcuts(config, shortcuts, None, None, None, window, cx)
    }

    #[allow(clippy::too_many_arguments)]
    fn init_with_shortcuts(
        config: DesktopConfig,
        shortcuts: Rc<ShortcutRuntime>,
        shared_external_edits: Option<Rc<RefCell<ExternalEditStore>>>,
        worker_override: Option<CadetWorker>,
        watcher_override: Option<ProjectWatcher>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        init_tab_textarea_keybindings(cx);
        let (prefs, prefs_notice) = DesktopPrefs::load_from(&config.cadet_home);
        let palette = apply_theme(prefs.theme_mode, window.appearance(), cx);
        let mut model = AppModel::new(config.cadet_home.clone(), prefs.theme_mode);
        model.sidebar_collapsed = prefs.sidebar_collapsed;
        if let Some(last_nav) = prefs.last_nav.as_deref().and_then(parse_nav_target) {
            model.nav = last_nav;
        }

        let worker = worker_override.unwrap_or_else(|| CadetWorker::new(config.cadet_home.clone()));
        let (task_sync, sync_events) =
            TaskSync::start(config.cadet_home.clone(), worker.adapters());
        let (watcher, watcher_notice) = match watcher_override {
            Some(w) => (Some(w), None),
            None if config.enable_watcher => {
                let watcher_res = match config.watcher_poll_interval {
                    Some(poll_interval) => {
                        ProjectWatcher::new_polling(crate::watcher::DEFAULT_DEBOUNCE, poll_interval)
                    }
                    None => ProjectWatcher::with_default_debounce(),
                };
                match watcher_res {
                    Ok(w) => (Some(w), None),
                    Err(err) => (None, Some(format!("File watcher unavailable: {err}"))),
                }
            }
            None => (None, None),
        };

        let settings_controller = SettingsWindowController::new(cx);
        let settings_sub = cx.observe_self(|this, cx| {
            this.settings_controller
                .update_data(|| this.settings_data(), cx);
        });
        let settings_release = cx.on_release(|this, cx| {
            this.settings_controller
                .update_data(SettingsData::default, cx);
        });
        let focus_handle = cx.focus_handle();
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter tasks…"));
        let window_handle = window.window_handle();
        let window_id = window_handle.window_id();

        let _app_context_guard = shortcuts.activate_context(window_id, CTX_APP, cx).ok();
        let route_context_guard = shortcuts.activate_context(window_id, CTX_LIST, cx).ok();

        let worker_rx = worker.events();
        let worker_task = cx.spawn_in(window, async move |weak, cx| {
            while let Ok(event) = worker_rx.recv().await {
                if update_here(&weak, cx, |this, window, cx| {
                    this.handle_worker_event(event, window, cx);
                })
                .is_none()
                {
                    break;
                }
            }
        });

        let home = config.cadet_home.clone();
        let settings_task = cx.spawn(async move |weak, cx| {
            let mut seen = None;
            loop {
                let home = home.clone();
                let now = cx
                    .background_executor()
                    .spawn(async move { settings_state(&home) })
                    .await;
                let changed = seen.replace(now).is_some_and(|seen| seen != now);
                if weak
                    .update(cx, |this, cx| this.check_sources(changed, cx))
                    .is_err()
                {
                    break;
                }
                cx.background_executor()
                    .timer(SETTINGS_CHECK_INTERVAL)
                    .await;
            }
        });

        let sync_task = cx.spawn_in(window, async move |weak, cx| {
            while let Ok(event) = sync_events.recv().await {
                if update_here(&weak, cx, |this, window, cx| {
                    this.handle_sync_event(event, window, cx)
                })
                .is_none()
                {
                    break;
                }
            }
        });
        let mut tasks = vec![worker_task, settings_task, sync_task];
        if let Some(watcher_ref) = &watcher {
            let watch_rx = watcher_ref.events();
            tasks.push(cx.spawn_in(window, async move |weak, cx| {
                while let Ok(project_id) = watch_rx.recv().await {
                    if update_here(&weak, cx, |this, _, cx| {
                        this.request_refresh_project(&project_id, cx);
                    })
                    .is_none()
                    {
                        break;
                    }
                }
            }));
        }

        let external_edits = match shared_external_edits {
            Some(store) => store,
            None => {
                let store = Rc::new(RefCell::new(ExternalEditStore::new()));
                let draft_watch_rx = store.borrow().draft_watcher.events();
                tasks.push(cx.spawn_in(window, async move |weak, cx| {
                    while let Ok(event) = draft_watch_rx.recv().await {
                        if update_here(&weak, cx, |this, _, cx| {
                            this.handle_draft_watch_event(event, cx);
                        })
                        .is_none()
                        {
                            break;
                        }
                    }
                }));
                store
            }
        };

        let search_sub = cx.subscribe_in(
            &search_input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Focus => {
                    let window_id = window.window_handle().window_id();
                    this.shortcuts.interrupt_pending_chords(window_id, cx);
                }
                InputEvent::Change => {
                    this.model.filter.query = state.read(cx).value().to_string();
                    this.model.restart_selection();
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.focus_list(window, cx);
                }
                InputEvent::Blur => {}
            },
        );

        let appearance_sub = cx.observe_window_appearance(window, |this, window, cx| {
            this.sync_appearance(window, cx);
        });

        let was_active = window.is_window_active();
        let activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            let is_active = window.is_window_active();
            if is_active && !this.was_active {
                this.load_workspace(cx);
                this.refresh_sources(SOURCE_FOCUS_AGE, cx);
            }
            this.was_active = is_active;
        });

        // Dock > Quit, logout and shutdown cannot be held up by a question.
        let on_quit = cx.on_app_quit(|this, _| {
            this.worker.finish();
            async {}
        });

        let weak_close = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            weak_close
                .update(cx, |this, cx| {
                    this.may_leave(Leave::CloseWindow, window, cx)
                })
                .unwrap_or(true)
        });

        let focus_lost_sub = cx.on_focus_lost(window, |this, window, cx| {
            if window.window_handle() != this.window_handle || window.has_active_dialog(cx) {
                return;
            }
            let target = window
                .focus_lost_restore_target(cx)
                .filter(|h| this.focus_handle.contains(h, window))
                .unwrap_or_else(|| this.focus_handle.clone());
            target.focus(window, cx);
            this.remember_page_focus(&target);
            window.defer(cx, |window, _| window.refresh());
        });

        focus_handle.focus(window, cx);

        let mut this = Self {
            config,
            window_handle,
            prefs,
            prefs_notice,
            prefs_save_dirty: false,
            prefs_save_task: None,
            palette,
            model,
            worker,
            task_sync,
            sync_page_open: false,
            sync_compatibility_notices: HashSet::new(),
            watcher,
            watcher_notice,
            db_check_task: None,
            db_stamps: HashMap::new(),
            db_stamp_epochs: HashMap::new(),
            next_db_stamp_epoch: 1,
            md_check_task: None,
            md_stamps: HashMap::new(),
            md_known_rel_paths: HashMap::new(),
            md_stamp_epochs: HashMap::new(),
            next_md_stamp_epoch: 1,
            external_edits,
            startup_pending_edits_shown: false,
            shortcuts,
            settings_controller,
            focus_handle,
            dialog_was_open: false,
            focus_before_dialog: None,
            search_input,
            list_scroll_handle: ScrollHandle::new(),
            _app_context_guard,
            route_context: CTX_LIST,
            route_context_guard,
            detail_editor: None,
            detail_load_error: None,
            pending_detail_saves: HashMap::new(),
            queued_detail_save: None,
            detail_force_reload: None,
            detail_min_gen: 0,
            detail_fetch_requested_gen: 0,
            detail_fetched_gen: 0,
            detail_fresh_at_gen: 0,
            remote_projects_asked: HashMap::new(),
            active_delete_dialog: None,
            active_quick_create: None,
            pending_quick_create_on_load: false,
            external_editor_override: None,
            grace_deadline_ms: None,
            grace_retry_state: HashMap::new(),
            grace_task: None,
            lock_retry_base: PROJECT_LOCK_RETRY_BASE,
            lock_retry_state: HashMap::new(),
            lock_retry_deadline: None,
            lock_retry_task: None,
            toast: None,
            toast_task: None,
            persistent_alerts: Vec::new(),
            next_alert_id: 1,
            pending_create_titles: HashMap::new(),
            active_requests: 0,
            pending_undos: HashSet::new(),
            unanswered_writes: Vec::new(),
            unanswered_changes: Vec::new(),
            source_saves: VecDeque::new(),
            undo_question: None,
            leaving: None,
            was_active,
            sidebar_drag: None,
            today_override: None,
            _tasks: tasks,
            _subscriptions: vec![
                search_sub,
                appearance_sub,
                activation_sub,
                on_quit,
                settings_sub,
                settings_release,
                focus_lost_sub,
            ],
        };
        this.load_workspace(cx);
        this.refresh_sources(Duration::ZERO, cx);
        this
    }

    fn remember_page_focus(&mut self, handle: &FocusHandle) {
        self.focus_before_dialog = Some((
            self.model.route.clone(),
            self.sync_page_open,
            handle.downgrade(),
        ));
    }

    pub(super) fn remember_root_focus(&mut self) {
        self.focus_before_dialog = Some((
            self.model.route.clone(),
            self.sync_page_open,
            self.focus_handle.downgrade(),
        ));
    }

    pub(super) fn snapshot_page_focus(&mut self, window: &mut Window, cx: &mut App) {
        if window.window_handle() == self.window_handle
            && !window.has_active_dialog(cx)
            && !self.dialog_was_open
            && let Some(focused) = window.focused(cx)
        {
            self.focus_before_dialog = Some((
                self.model.route.clone(),
                self.sync_page_open,
                focused.downgrade(),
            ));
        }
    }

    fn is_valid_page_focus(
        &self,
        route: &Route,
        sync_page_open: bool,
        handle: &FocusHandle,
        window: &Window,
        cx: &App,
    ) -> bool {
        if route != &self.model.route || sync_page_open != self.sync_page_open {
            return false;
        }
        if handle == &self.focus_handle {
            return true;
        }
        if !self.sync_page_open
            && self.model.route == Route::List
            && handle == &self.search_input.read(cx).focus_handle(cx)
        {
            return true;
        }
        if !self.sync_page_open
            && let Some(editor) = self.detail_editor.as_ref()
            && handle == &editor.body_textarea.read(cx).focus_handle(cx)
        {
            return editor.body_editing();
        }
        self.focus_handle.contains(handle, window) && handle.is_rendered(window)
    }

    fn restore_keyboard_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.window_handle() != self.window_handle || window.has_active_dialog(cx) {
            return;
        }
        let saved = self.focus_before_dialog.take();
        let target = if let Some(handle) = saved.and_then(|(route, sync_open, weak)| {
            let handle = weak.upgrade()?;
            self.is_valid_page_focus(&route, sync_open, &handle, window, cx)
                .then_some(handle)
        }) {
            handle
        } else if !self.sync_page_open
            && let Some(editor) = self.detail_editor.as_ref()
            && editor.body_editing()
        {
            editor.body_textarea.read(cx).focus_handle(cx)
        } else {
            self.focus_handle.clone()
        };
        if target != self.focus_handle {
            let window_id = window.window_handle().window_id();
            self.shortcuts
                .registry
                .update(cx, |reg, _| reg.interrupt(window_id));
        }
        target.focus(window, cx);
        self.remember_page_focus(&target);
    }

    pub fn active_requests(&self) -> usize {
        self.active_requests
    }

    pub fn model(&self) -> &AppModel {
        &self.model
    }

    pub fn flush_watcher(&self) {
        if let Some(watcher) = &self.watcher {
            watcher.flush();
        }
    }

    pub fn sidebar_width(&self) -> u16 {
        self.prefs.sidebar_width
    }

    pub fn detail_editor(&self) -> Option<&DetailEditorState> {
        self.detail_editor.as_ref()
    }

    pub fn detail_editor_mut(&mut self) -> Option<&mut DetailEditorState> {
        self.detail_editor.as_mut()
    }

    pub fn detail_has_unsaved_edits(&self) -> bool {
        self.detail_editor
            .as_ref()
            .is_some_and(DetailEditorState::is_dirty)
    }

    pub fn show_notice(
        &mut self,
        message: impl Into<String>,
        is_error: bool,
        cx: &mut Context<Self>,
    ) {
        self.show_toast(message, is_error, cx);
    }

    pub fn search_input(&self) -> &Entity<InputState> {
        &self.search_input
    }

    pub fn shortcuts(&self) -> &ShortcutRuntime {
        &self.shortcuts
    }

    pub fn settings_controller(&self) -> &SettingsWindowController {
        &self.settings_controller
    }

    pub fn prefs(&self) -> &DesktopPrefs {
        &self.prefs
    }

    pub fn palette(&self) -> CadetPalette {
        self.palette
    }

    pub fn today(&self) -> jiff::civil::Date {
        self.today_override.unwrap_or_else(today_local)
    }

    #[cfg(test)]
    pub(crate) fn persistent_alerts(&self) -> Vec<String> {
        self.persistent_alerts
            .iter()
            .map(PersistentAlert::display_message)
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn dismiss_persistent_alert_by_id(&mut self, alert_id: u64, cx: &mut Context<Self>) {
        self.persistent_alerts.retain(|a| a.id != alert_id);
        cx.notify();
    }

    pub fn set_lock_retry_base(&mut self, base: Duration) {
        self.lock_retry_base = base.max(Duration::from_millis(1));
    }

    #[cfg(test)]
    pub(crate) fn set_crash_plan(&self, plan: Option<crate::service::CrashPlan>) {
        self.worker.set_crash_plan(plan);
    }

    pub fn set_today_override(&mut self, date: Option<jiff::civil::Date>) {
        self.today_override = date;
    }

    pub fn focus_list(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
    }

    pub fn select_nav(&mut self, nav: NavTarget, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_page_open = false;
        if self.model.route != Route::List && self.detail_has_unsaved_edits() {
            self.show_toast("Save or discard unsaved edits before leaving.", true, cx);
            return;
        }
        if self.model.route != Route::List {
            self.pop_detail_internal(window, cx);
        }
        self.model.show_nav(nav.clone());
        self.scroll_selection_into_view();
        self.prefs.last_nav = Some(format_nav_target(&nav));
        self.save_prefs(cx);
        self.focus_handle.focus(window, cx);
        self.remember_root_focus();
        cx.notify();
    }

    pub fn select_task_for_picker(&mut self, task_ref: TaskRef, cx: &mut Context<Self>) {
        self.model.select(task_ref);
        self.scroll_selection_into_view();
        cx.notify();
    }

    pub fn select_task_row(
        &mut self,
        task_ref: TaskRef,
        open_detail: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.model.select(task_ref.clone());
        self.scroll_selection_into_view();
        if open_detail {
            self.push_detail(task_ref, window, cx);
        } else {
            self.focus_handle.focus(window, cx);
            cx.notify();
        }
    }

    pub fn push_detail(&mut self, task_ref: TaskRef, window: &mut Window, cx: &mut Context<Self>) {
        let current_snapshot = self.model.project_snapshot(&task_ref.project_id);
        let keep_editor = self.detail_editor.as_ref().is_some_and(|editor| {
            editor.matches(&task_ref.project_id, &task_ref.uid)
                && current_snapshot.is_some_and(|snap| editor.detail.matches_snapshot(snap))
        });
        if !keep_editor {
            if self.detail_editor.is_some() && self.detail_has_unsaved_edits() {
                self.show_toast(
                    "Save or discard unsaved edits before opening another task.",
                    true,
                    cx,
                );
                return;
            }
            self.detail_editor = None;
            self.detail_load_error = None;
            self.model.active_detail = None;
            self.pending_detail_saves.clear();
            self.queued_detail_save = None;
            self.detail_force_reload = None;
        }
        let generation = self.model.next_detail_gen();
        if !keep_editor {
            self.bump_detail_min_gen(generation);
        }
        self.model.push_detail(task_ref.clone());
        self.swap_route_context(CTX_DETAIL, window, cx);
        self.focus_handle.focus(window, cx);
        self.remember_root_focus();
        self.load_detail(task_ref, generation, true);
        cx.notify();
    }

    fn is_remote(&self, project_id: &str) -> bool {
        self.model
            .project_snapshot(project_id)
            .is_some_and(|project| project.remote.is_some())
    }

    // A task of a source is drawn from the cache at once. `fetch` also asks its server.
    fn load_detail(&mut self, task: TaskRef, generation: u64, fetch: bool) -> bool {
        let remote = self.is_remote(&task.project_id);
        let queued = self.queue_enabled(&task.project_id);
        let fetch = !remote || fetch && self.model.remote_problem(&task.project_id).is_none();
        let fetch = fetch && !queued;
        let mut fetched = false;
        for cached in [remote.then_some(true), fetch.then_some(false)]
            .into_iter()
            .flatten()
        {
            let status = self.send_worker(WorkerCommand::LoadDetail {
                project_id: task.project_id.clone(),
                uid: task.uid.clone(),
                generation,
                cached,
            });
            if (!cached || queued) && status == WorkerEnqueue::Enqueued {
                self.detail_fetch_requested_gen = self.detail_fetch_requested_gen.max(generation);
                fetched = true;
            }
        }
        fetched
    }

    fn bump_detail_min_gen(&mut self, generation: u64) {
        self.detail_min_gen = self.detail_min_gen.max(generation);
        self.detail_force_reload
            .take_if(|pending| pending.min_gen < generation);
        if let Some(editor) = self.detail_editor.as_mut() {
            editor
                .pending_keep_mine
                .take_if(|pending| pending.min_gen < generation);
        }
    }

    pub fn pop_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.detail_has_unsaved_edits() {
            self.show_toast("Save or discard unsaved edits before leaving.", true, cx);
            return;
        }
        self.pop_detail_internal(window, cx);
        self.scroll_selection_into_view();
        self.focus_handle.focus(window, cx);
        self.remember_root_focus();
        cx.notify();
    }

    fn pop_detail_internal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.model.pop_detail();
        self.forget_settled_departure();
        self.page_closed(window, cx);
    }

    // An undo on its way may still bring the task of the closed page back.
    fn forget_settled_departure(&mut self) {
        if self.model.route == Route::List && self.pending_undos.is_empty() {
            self.model.forget_own_departure();
        }
    }

    fn page_closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.detail_editor = None;
        self.detail_load_error = None;
        self.pending_detail_saves.clear();
        self.queued_detail_save = None;
        self.detail_force_reload = None;
        self.detail_min_gen = self.model.detail_gen.saturating_add(1);
        self.swap_route_context(CTX_LIST, window, cx);
        if self.model.removed_project.is_some() {
            self.load_workspace(cx);
        }
    }

    pub fn handle_detail_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = self.detail_editor.as_mut() {
            if editor.body_editing() {
                editor.exit_body_edit();
                self.focus_handle.focus(window, cx);
                self.remember_root_focus();
                cx.notify();
                return;
            }
            if editor.has_focused_input(window, cx) {
                self.focus_handle.focus(window, cx);
                self.remember_root_focus();
                cx.notify();
                return;
            }
        }
        if is_cadet_control_context(window) {
            self.focus_handle.focus(window, cx);
            self.remember_root_focus();
            cx.notify();
            return;
        }
        self.pop_detail(window, cx);
    }

    pub fn set_detail_body_editing(
        &mut self,
        editing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let has_text = self.detail_editor.as_ref().is_some_and(|e| e.body_dirty);
        if editing && !has_text {
            let project_id = match &self.model.route {
                Route::Detail(task) => Some(task.project_id.clone()),
                Route::List => None,
            };
            let refused = self.refuse_detail_change(cx)
                || project_id
                    .as_deref()
                    .is_some_and(|id| self.refuse_capability(id, Capability::EditDescription, cx));
            if refused {
                return;
            }
        }
        let registry = self.shortcuts.registry.clone();
        let Some(editor) = self.detail_editor.as_mut() else {
            return;
        };
        if editing {
            editor.enter_body_edit(window, cx, &registry);
            let handle = editor.body_textarea.read(cx).focus_handle(cx);
            self.remember_page_focus(&handle);
        } else {
            editor.exit_body_edit();
            self.focus_handle.focus(window, cx);
            self.remember_root_focus();
        }
        cx.notify();
    }

    pub fn toggle_detail_body_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let currently_editing = self
            .detail_editor
            .as_ref()
            .is_some_and(DetailEditorState::body_editing);
        self.set_detail_body_editing(!currently_editing, window, cx);
    }

    pub fn commit_detail_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.refuse_detail_change(cx) {
            return;
        }
        let Some(editor) = self.detail_editor.as_mut() else {
            return;
        };
        let raw = editor.title_input.read(cx).value().to_string();
        if let Err(err) = cadet_app::check_title(&raw) {
            editor.title_error = Some(err);
            cx.notify();
            return;
        }
        editor.title_error = None;
        if raw == editor.detail.task.title {
            editor.title_dirty = false;
            self.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }
        let expected_revision = editor.base_revision.clone();
        let changes = TaskChanges {
            title: Some(raw.clone()),
            ..Default::default()
        };
        self.send_detail_update(
            changes,
            PendingDetailSave {
                title: Some(raw),
                ..Default::default()
            },
            expected_revision,
            cx,
        );
        self.focus_handle.focus(window, cx);
    }

    pub fn discard_detail_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = self.detail_editor.as_mut() {
            editor.discard_title(window, cx);
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub fn commit_detail_body(
        &mut self,
        exit_edit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_detail_change(cx) {
            return;
        }
        let Some(editor) = self.detail_editor.as_mut() else {
            return;
        };
        let raw = editor.body_textarea.read(cx).value().to_string();
        if raw == editor.detail.task.body {
            editor.body_dirty = false;
            if exit_edit {
                editor.exit_body_edit();
                self.restore_keyboard_focus(window, cx);
            }
            cx.notify();
            return;
        }
        editor.body_dirty = true;
        let expected_revision = editor.base_revision.clone();
        let changes = TaskChanges {
            body: Some(raw.clone()),
            ..Default::default()
        };
        self.send_detail_update(
            changes,
            PendingDetailSave {
                body: Some(raw),
                exit_body_edit: exit_edit,
                ..Default::default()
            },
            expected_revision,
            cx,
        );
    }

    pub fn discard_detail_body(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = self.detail_editor.as_mut() {
            editor.discard_body(window, cx);
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub fn commit_detail_custom_field(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_detail_change(cx) {
            return;
        }
        let Some(editor) = self.detail_editor.as_mut() else {
            return;
        };
        let (changes, pending) = match editor.build_single_field_change(name, window, cx) {
            Ok(Some(res)) => res,
            Ok(None) => {
                self.focus_handle.focus(window, cx);
                cx.notify();
                return;
            }
            Err(_) => {
                cx.notify();
                return;
            }
        };
        let expected_revision = editor.base_revision.clone();
        self.send_detail_update(changes, pending, expected_revision, cx);
        self.focus_handle.focus(window, cx);
    }

    pub fn commit_detail_list_field_input(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_detail_change(cx) {
            return;
        }
        let Some(editor) = self.detail_editor.as_mut() else {
            return;
        };
        let Some(CustomFieldEditor::List { items, input, .. }) = editor.custom_fields.get(name)
        else {
            return;
        };
        let raw = input.read(cx).value().to_string();
        if raw.trim().is_empty() {
            return;
        }
        let next = crate::views::detail::merge_list_items(items, &raw);
        let disk_matches =
            editor.detail.task.fields.get(name) == Some(&FieldValue::List(next.clone()));
        if next == *items && disk_matches {
            if let Some(CustomFieldEditor::List {
                input,
                items_dirty,
                input_dirty,
                cleared,
                error,
                ..
            }) = editor.custom_fields.get_mut(name)
            {
                input.update(cx, |state, cx| state.set_value("", window, cx));
                *items_dirty = false;
                *input_dirty = false;
                *cleared = false;
                *error = None;
            }
            self.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }
        if let Some(CustomFieldEditor::List {
            items,
            items_dirty,
            cleared,
            error,
            ..
        }) = editor.custom_fields.get_mut(name)
        {
            *items = next.clone();
            *items_dirty = !disk_matches;
            *cleared = false;
            *error = None;
        }
        let expected_revision = editor.base_revision.clone();
        let mut changes = TaskChanges::default();
        changes
            .fields
            .insert(name.to_string(), Some(FieldValue::List(next.clone())));
        let mut pending = PendingDetailSave::default();
        pending
            .list_commits
            .insert(name.to_string(), (next, Some(raw), false));
        self.send_detail_update(changes, pending, expected_revision, cx);
        self.focus_handle.focus(window, cx);
    }

    pub fn remove_detail_list_item(
        &mut self,
        name: &str,
        item: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_detail_change(cx) {
            return;
        }
        let Some(editor) = self.detail_editor.as_mut() else {
            return;
        };
        let Some(CustomFieldEditor::List { items, .. }) = editor.custom_fields.get(name) else {
            return;
        };
        let next: Vec<String> = items
            .iter()
            .filter(|i| i.as_str() != item)
            .cloned()
            .collect();
        if next == *items {
            return;
        }
        let disk_matches =
            editor.detail.task.fields.get(name) == Some(&FieldValue::List(next.clone()));
        if let Some(CustomFieldEditor::List {
            items,
            items_dirty,
            cleared,
            error,
            ..
        }) = editor.custom_fields.get_mut(name)
        {
            *items = next.clone();
            *items_dirty = !disk_matches;
            *cleared = false;
            *error = None;
        }
        let expected_revision = editor.base_revision.clone();
        let mut changes = TaskChanges::default();
        changes
            .fields
            .insert(name.to_string(), Some(FieldValue::List(next.clone())));
        let mut pending = PendingDetailSave::default();
        pending
            .list_commits
            .insert(name.to_string(), (next, None, false));
        self.send_detail_update(changes, pending, expected_revision, cx);
        self.focus_handle.focus(window, cx);
    }

    pub fn set_detail_bool_field(
        &mut self,
        name: &str,
        value: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_detail_change(cx) {
            return;
        }
        let Some(editor) = self.detail_editor.as_mut() else {
            return;
        };
        let disk_matches = editor.detail.task.fields.get(name) == Some(&FieldValue::Bool(value));
        let cur_matches = matches!(
            editor.custom_fields.get(name),
            Some(CustomFieldEditor::Bool { value: Some(cur), .. }) if *cur == value
        );
        if disk_matches && cur_matches {
            if !window.last_input_was_keyboard() {
                self.focus_handle.focus(window, cx);
            }
            return;
        }
        if let Some(CustomFieldEditor::Bool {
            value: cur,
            dirty,
            error,
            ..
        }) = editor.custom_fields.get_mut(name)
        {
            *cur = Some(value);
            *dirty = !disk_matches;
            *error = None;
        }
        if disk_matches {
            if !window.last_input_was_keyboard() {
                self.focus_handle.focus(window, cx);
            }
            cx.notify();
            return;
        }
        let expected_revision = editor.base_revision.clone();
        let mut changes = TaskChanges::default();
        changes
            .fields
            .insert(name.to_string(), Some(FieldValue::Bool(value)));
        let mut pending = PendingDetailSave::default();
        pending.bool_values.insert(name.to_string(), Some(value));
        self.send_detail_update(changes, pending, expected_revision, cx);
        if !window.last_input_was_keyboard() {
            self.focus_handle.focus(window, cx);
        }
    }

    pub fn open_detail_enum_picker(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_detail_change(cx) {
            return;
        }
        self.snapshot_page_focus(window, cx);
        let Some(editor) = self.detail_editor.as_ref() else {
            return;
        };
        let Some(CustomFieldEditor::Enum { options, value, .. }) = editor.custom_fields.get(name)
        else {
            return;
        };
        let field_name = crate::views::qualified_display_name_map(&editor.detail.config)
            .get(name)
            .cloned()
            .unwrap_or_else(|| name.to_string());
        let field_for_cb = name.to_string();
        let current = value.clone();
        let options = options.clone();
        let weak = cx.weak_entity();
        open_enum_picker(
            TriageContext {
                registry: self.shortcuts.registry.clone(),
                palette: self.palette,
            },
            field_name,
            current,
            options,
            move |choice, _, app| {
                let _ = weak.update(app, |this, cx| {
                    let Some(editor) = this.detail_editor.as_mut() else {
                        return;
                    };
                    let disk_matches = editor.detail.task.fields.get(&field_for_cb)
                        == Some(&FieldValue::Str(choice.clone()));
                    let cur_matches = matches!(
                        editor.custom_fields.get(&field_for_cb),
                        Some(CustomFieldEditor::Enum { value: Some(cur), .. }) if cur == &choice
                    );
                    if disk_matches && cur_matches {
                        return;
                    }
                    if let Some(CustomFieldEditor::Enum {
                        value: cur,
                        dirty,
                        error,
                        ..
                    }) = editor.custom_fields.get_mut(&field_for_cb)
                    {
                        *cur = Some(choice.clone());
                        *dirty = !disk_matches;
                        *error = None;
                    }
                    if disk_matches {
                        cx.notify();
                        return;
                    }
                    let expected_revision = editor.base_revision.clone();
                    let mut changes = TaskChanges::default();
                    changes
                        .fields
                        .insert(field_for_cb.clone(), Some(FieldValue::Str(choice.clone())));
                    let mut pending = PendingDetailSave::default();
                    pending
                        .enum_values
                        .insert(field_for_cb.clone(), Some(choice));
                    this.send_detail_update(changes, pending, expected_revision, cx);
                });
            },
            window,
            cx,
        );
    }

    pub fn clear_detail_custom_field(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_detail_change(cx) {
            return;
        }
        let Some(editor) = self.detail_editor.as_mut() else {
            return;
        };
        if let Some(field_editor) = editor.custom_fields.get(name)
            && field_editor.def().required
        {
            editor.set_field_error(name, Some("Required field.".into()));
            cx.notify();
            return;
        }
        let on_disk = editor.detail.task.fields.contains_key(name);
        if !on_disk {
            if let Some(field_editor) = editor.custom_fields.get_mut(name) {
                field_editor.reset_from_value(None, window, cx);
            }
            self.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }
        let mut pending = PendingDetailSave::default();
        if let Some(field_editor) = editor.custom_fields.get_mut(name) {
            match field_editor {
                CustomFieldEditor::Input { .. } | CustomFieldEditor::Text { .. } => {
                    pending.input_texts.insert(name.to_string(), String::new());
                }
                CustomFieldEditor::Bool { .. } => {
                    pending.bool_values.insert(name.to_string(), None);
                }
                CustomFieldEditor::Enum { .. } => {
                    pending.enum_values.insert(name.to_string(), None);
                }
                CustomFieldEditor::List { .. } => {
                    pending
                        .list_commits
                        .insert(name.to_string(), (Vec::new(), Some(String::new()), true));
                }
            }
            field_editor.mark_cleared(true, window, cx);
        }
        let expected_revision = editor.base_revision.clone();
        let mut changes = TaskChanges::default();
        changes.fields.insert(name.to_string(), None);
        self.send_detail_update(changes, pending, expected_revision, cx);
        self.focus_handle.focus(window, cx);
    }

    pub fn remove_detail_tag(&mut self, tag: &str, cx: &mut Context<Self>) {
        let Some(editor) = self.detail_editor.as_ref() else {
            return;
        };
        let task_ref = TaskRef {
            project_id: editor.detail.project.id.clone(),
            uid: editor.detail.task.uid.as_str().to_string(),
            key: editor.detail.task.key.clone(),
        };
        let change = TagChange {
            remove: vec![tag.to_string()],
            ..Default::default()
        };
        self.request_tag_change(task_ref, change, cx);
    }

    pub fn open_add_prerequisite_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_link_picker(false, window, cx);
    }

    pub fn open_parent_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_link_picker(true, window, cx);
    }

    fn open_link_picker(&mut self, parent: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.refuse_detail_change(cx) {
            return;
        }
        self.snapshot_page_focus(window, cx);
        let Some(project_id) = self
            .detail_editor
            .as_ref()
            .map(|editor| editor.detail.project.id.clone())
        else {
            return;
        };
        let needed = if parent {
            Capability::ChangeParent
        } else {
            Capability::ChangeDependencies
        };
        if self.refuse_capability(&project_id, needed, cx) {
            return;
        }
        let Some(editor) = self.detail_editor.as_ref() else {
            return;
        };
        let project_tasks = self
            .model
            .project_snapshot(&project_id)
            .map(|p| p.tasks.as_slice())
            .unwrap_or(&[]);
        let candidates = if parent {
            project_tasks
                .iter()
                .filter(|row| row.summary.uid != editor.detail.task.uid.as_str())
                .cloned()
                .collect()
        } else {
            detail_prerequisite_candidates(&editor.detail, project_tasks)
        };
        let task = TaskRef {
            project_id,
            uid: editor.detail.task.uid.as_str().to_string(),
            key: editor.detail.task.key.clone(),
        };
        let expected = editor.detail.task.parent.clone();
        let title = if task.key.number == 0 {
            if parent {
                "Set Parent".into()
            } else {
                "Add Prerequisite".into()
            }
        } else if parent {
            format!("Set Parent · {}", task.key)
        } else {
            format!("Add Prerequisite · {}", task.key)
        };
        let weak = cx.weak_entity();
        open_prerequisite_picker(
            TriageContext {
                registry: self.shortcuts.registry.clone(),
                palette: self.palette,
            },
            title,
            candidates,
            move |target_uid, _, app| {
                let _ = weak.update(app, |this, cx| {
                    if parent {
                        this.request_parent_change(
                            task.clone(),
                            expected.clone(),
                            Some(target_uid),
                            cx,
                        );
                    } else {
                        this.request_add_prerequisite(target_uid, cx);
                    }
                });
            },
            window,
            cx,
        );
    }

    pub fn request_parent_change(
        &mut self,
        task: TaskRef,
        expected_parent: Option<cadet_core::TaskUid>,
        target: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_capability(&task.project_id, Capability::ChangeParent, cx) {
            return;
        }
        let target_project = target
            .as_deref()
            .and_then(|value| self.find_project_for_target(value));
        let project_generation = self.model.next_project_gen(&task.project_id);
        let detail_generation = self.model.next_detail_gen();
        if matches!(&self.model.route, Route::Detail(open) if open.project_id == task.project_id && open.uid == task.uid)
        {
            self.bump_detail_min_gen(detail_generation);
        }
        self.send_task_change(
            WorkerCommand::SetParent {
                project_id: task.project_id,
                uid: task.uid,
                expected_parent,
                target,
                target_project,
                detail_generation,
                project_generation,
                today: self.today(),
            },
            cx,
        );
        cx.notify();
    }

    fn find_project_for_target(&self, target: &str) -> Option<String> {
        let trimmed = target.trim();
        if let Some((proj, _)) = crate::service::parse_qualified_target(trimmed) {
            return Some(proj.to_string());
        }
        self.model.projects().find_map(|p| {
            p.tasks
                .iter()
                .any(|t| t.summary.uid == trimmed || t.summary.key.to_string() == trimmed)
                .then(|| p.project.id.clone())
        })
    }

    pub fn request_add_prerequisite(&mut self, target_uid: String, cx: &mut Context<Self>) {
        let Route::Detail(task_ref) = self.model.route.clone() else {
            return;
        };
        if self.refuse_capability(&task_ref.project_id, Capability::ChangeDependencies, cx) {
            return;
        }
        let detail_generation = self.model.next_detail_gen();
        self.bump_detail_min_gen(detail_generation);
        let project_generation = self.model.next_project_gen(&task_ref.project_id);
        let target_project = self.find_project_for_target(&target_uid);
        let today = self.today();
        self.send_task_change(
            WorkerCommand::AddDependency {
                project_id: task_ref.project_id,
                uid: task_ref.uid,
                target: target_uid,
                target_project,
                detail_generation,
                project_generation,
                today,
            },
            cx,
        );
        cx.notify();
    }

    pub fn request_remove_prerequisite(&mut self, target_uid: String, cx: &mut Context<Self>) {
        self.request_remove_prerequisite_inner(target_uid, false, cx);
    }

    pub fn request_remove_stored_prerequisite(
        &mut self,
        stored_link: String,
        cx: &mut Context<Self>,
    ) {
        self.request_remove_prerequisite_inner(stored_link, true, cx);
    }

    fn request_remove_prerequisite_inner(
        &mut self,
        target_uid: String,
        exact_stored: bool,
        cx: &mut Context<Self>,
    ) {
        let Route::Detail(task_ref) = self.model.route.clone() else {
            return;
        };
        if self.refuse_capability(&task_ref.project_id, Capability::ChangeDependencies, cx) {
            return;
        }
        let detail_generation = self.model.next_detail_gen();
        self.bump_detail_min_gen(detail_generation);
        let project_generation = self.model.next_project_gen(&task_ref.project_id);
        let target_project = self.find_project_for_target(&target_uid);
        let today = self.today();
        self.send_task_change(
            WorkerCommand::RemoveDependency {
                project_id: task_ref.project_id,
                uid: task_ref.uid,
                target: target_uid,
                exact_stored,
                target_project,
                detail_generation,
                project_generation,
                today,
            },
            cx,
        );
        cx.notify();
    }

    pub fn navigate_to_prerequisite(
        &mut self,
        target_ref: TaskRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.detail_has_unsaved_edits() {
            self.show_toast(
                "Save or discard unsaved edits before opening another task.",
                true,
                cx,
            );
            return;
        }
        self.push_detail(target_ref, window, cx);
        self.focus_handle.focus(window, cx);
    }

    pub(crate) fn retry_detail_load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let was_control = is_cadet_control_context(window);
        let Route::Detail(task_ref) = self.model.route.clone() else {
            return;
        };
        let has_matching_error = self.detail_editor.is_none()
            && self
                .detail_load_error
                .as_ref()
                .is_some_and(|err| err.matches(&task_ref.project_id, &task_ref.uid));
        if !has_matching_error {
            return;
        }
        self.detail_load_error = None;
        let generation = self.model.next_detail_gen();
        self.bump_detail_min_gen(generation);
        if !self.load_detail(task_ref.clone(), generation, true) {
            self.detail_load_error = Some(DetailLoadError {
                project_id: task_ref.project_id,
                uid: task_ref.uid,
                message: "Could not start reloading this task.".into(),
            });
            cx.notify();
            return;
        }
        if was_control && !window.has_active_dialog(cx) {
            self.focus_handle.focus(window, cx);
            self.remember_root_focus();
        }
        cx.notify();
    }

    pub(crate) fn retry_detail_conflict_load(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_control = is_cadet_control_context(window);
        let Route::Detail(task_ref) = self.model.route.clone() else {
            return;
        };
        let needs_load = self.detail_editor.as_ref().is_some_and(|editor| {
            editor.matches(&task_ref.project_id, &task_ref.uid)
                && editor
                    .conflict
                    .as_ref()
                    .is_some_and(|conflict| conflict.latest_detail.is_none())
        });
        if !needs_load {
            return;
        }
        self.detail_force_reload = None;
        if let Some(editor) = self.detail_editor.as_mut() {
            editor.conflict_load_error = None;
            editor.conflict_load_gone = false;
            editor.pending_keep_mine = None;
        }
        if self.is_remote(&task_ref.project_id) {
            if self.queue_enabled(&task_ref.project_id) {
                self.request_refresh_project(&task_ref.project_id, cx);
            } else {
                let generation = self.model.next_detail_gen();
                let status = self.send_worker(WorkerCommand::LoadDetail {
                    project_id: task_ref.project_id.clone(),
                    uid: task_ref.uid.clone(),
                    generation,
                    cached: false,
                });
                if status == WorkerEnqueue::Enqueued {
                    self.detail_fetch_requested_gen =
                        self.detail_fetch_requested_gen.max(generation);
                    if self.model.remote_problem(&task_ref.project_id).is_some() {
                        self.request_refresh_project(&task_ref.project_id, cx);
                    }
                } else if let Some(editor) = self.detail_editor.as_mut() {
                    editor.conflict_load_error =
                        Some("Could not start reloading from the server.".into());
                }
            }
        } else {
            self.refresh_active_detail(false, cx);
        }
        if was_control
            && !window.has_active_dialog(cx)
            && self
                .detail_editor
                .as_ref()
                .is_some_and(|editor| editor.conflict_load_error.is_none())
        {
            self.focus_handle.focus(window, cx);
            self.remember_root_focus();
        }
        cx.notify();
    }

    pub(crate) fn reload_shown_detail_conflict(
        &mut self,
        shown_revision: cadet_core::Revision,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let matches_shown = self
            .detail_editor
            .as_ref()
            .and_then(|editor| editor.conflict.as_ref())
            .and_then(|conflict| conflict.latest_detail.as_ref())
            .is_some_and(|detail| detail.revision == shown_revision);
        if !matches_shown {
            cx.notify();
            return;
        }
        self.reload_detail_from_disk(window, cx);
    }

    pub(crate) fn keep_mine_shown_detail_conflict(
        &mut self,
        shown_revision: cadet_core::Revision,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let matches_shown = self
            .detail_editor
            .as_ref()
            .and_then(|editor| editor.conflict.as_ref())
            .and_then(|conflict| conflict.latest_detail.as_ref())
            .is_some_and(|detail| detail.revision == shown_revision);
        if !matches_shown {
            cx.notify();
            return;
        }
        self.keep_mine_detail_edits_for(Some(shown_revision), window, cx);
    }

    pub fn reload_detail_from_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let latest = self
            .detail_editor
            .as_ref()
            .and_then(|e| e.conflict.as_ref())
            .and_then(|c| c.latest_detail.clone());
        if let Some(detail) = latest {
            if let Some(editor) = self.detail_editor.as_mut() {
                editor.apply_reload(detail.clone(), window, cx);
            }
            let generation = self.model.next_detail_gen();
            self.detail_force_reload = None;
            self.bump_detail_min_gen(generation);
            self.model.apply_detail(generation, detail);
            if !window.has_active_dialog(cx) {
                self.focus_handle.focus(window, cx);
                self.remember_root_focus();
            }
            cx.notify();
        } else {
            self.refresh_active_detail(true, cx);
        }
    }

    pub fn keep_mine_detail_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_mine_detail_edits_for(None, window, cx);
    }

    fn keep_mine_detail_edits_for(
        &mut self,
        shown_revision: Option<cadet_core::Revision>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_detail_change(cx) {
            return;
        }
        self.detail_force_reload = None;
        if self.awaits_change_of_page() {
            if let Some(editor) = self.detail_editor.as_mut() {
                editor.pending_keep_mine = Some(PendingKeepMine {
                    min_gen: 0,
                    shown_revision,
                });
            }
            return;
        }
        let expected_revision = {
            let Some(editor) = self.detail_editor.as_mut() else {
                return;
            };
            match editor.conflict.as_ref() {
                Some(conflict) => match conflict.latest_detail.as_ref() {
                    Some(detail) => detail.revision.clone(),
                    None => {
                        if let Some(generation) = self.refresh_active_detail(false, cx)
                            && let Some(editor) = self.detail_editor.as_mut()
                        {
                            editor.pending_keep_mine = Some(PendingKeepMine {
                                min_gen: generation,
                                shown_revision,
                            });
                        }
                        return;
                    }
                },
                None => editor.base_revision.clone(),
            }
        };
        let Some(editor) = self.detail_editor.as_mut() else {
            return;
        };
        let (changes, pending) = match editor.collect_dirty_changes(cx) {
            Ok(res) => res,
            Err(err) => {
                self.show_toast(err, true, cx);
                return;
            }
        };
        if !pending.has_changes() {
            self.reload_detail_from_disk(window, cx);
            return;
        }
        let (expected_title, expected_body) = {
            let base = editor
                .conflict
                .as_ref()
                .and_then(|conflict| conflict.latest_detail.as_ref())
                .filter(|detail| detail.revision == expected_revision)
                .map(|detail| &detail.task)
                .unwrap_or(&editor.detail.task);
            (
                changes.title.is_some().then(|| base.title.clone()),
                changes.body.is_some().then(|| base.body.clone()),
            )
        };
        self.send_detail_update_with_text(
            changes,
            pending,
            expected_revision,
            expected_title,
            expected_body,
            cx,
        );
        if !window.has_active_dialog(cx) {
            self.focus_handle.focus(window, cx);
            self.remember_root_focus();
        }
    }

    fn send_detail_update(
        &mut self,
        changes: TaskChanges,
        pending: PendingDetailSave,
        expected_revision: cadet_core::Revision,
        cx: &mut Context<Self>,
    ) {
        let base_task = match &self.model.route {
            Route::Detail(task_ref) => self
                .detail_editor
                .as_ref()
                .filter(|editor| editor.matches(&task_ref.project_id, &task_ref.uid))
                .filter(|editor| editor.base_revision == expected_revision)
                .map(|editor| &editor.detail.task),
            _ => None,
        };
        let expected_title = changes
            .title
            .is_some()
            .then(|| base_task.map(|task| task.title.clone()))
            .flatten();
        let expected_body = changes
            .body
            .is_some()
            .then(|| base_task.map(|task| task.body.clone()))
            .flatten();
        self.send_detail_update_with_text(
            changes,
            pending,
            expected_revision,
            expected_title,
            expected_body,
            cx,
        );
    }

    fn send_detail_update_with_text(
        &mut self,
        changes: TaskChanges,
        mut pending: PendingDetailSave,
        expected_revision: cadet_core::Revision,
        expected_title: Option<String>,
        expected_body: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Route::Detail(task_ref) = self.model.route.clone() else {
            return;
        };
        if changes.state.is_some()
            && self.refuse_capability(&task_ref.project_id, Capability::ChangeState, cx)
        {
            return;
        }
        if needed_edit(&changes, &TagChange::default())
            .is_some_and(|needed| self.refuse_capability(&task_ref.project_id, needed, cx))
        {
            return;
        }
        // The queue may become known while a save is still on its way past it.
        let direct = !self.queue_enabled(&task_ref.project_id)
            || self.pending_detail_saves.values().any(|save| save.direct);
        if direct && self.awaits_change_of_page() {
            match self.queued_detail_save.as_mut() {
                Some((queued_changes, queued_pending)) => {
                    if changes.title.is_some() {
                        queued_changes.title = changes.title;
                    }
                    if changes.body.is_some() {
                        queued_changes.body = changes.body;
                    }
                    for (k, v) in changes.fields {
                        queued_changes.fields.insert(k, v);
                    }
                    queued_pending.merge(pending);
                }
                None => {
                    self.queued_detail_save = Some((changes, pending));
                }
            }
            cx.notify();
            return;
        }
        let detail_generation = self.model.next_detail_gen();
        self.detail_force_reload = None;
        self.bump_detail_min_gen(detail_generation);
        let project_generation = self.model.next_project_gen(&task_ref.project_id);
        pending.direct = direct;
        self.pending_detail_saves.insert(detail_generation, pending);
        self.send_task_change(
            WorkerCommand::UpdateTask {
                project_id: task_ref.project_id,
                uid: task_ref.uid,
                expected_revision,
                expected_title,
                expected_body,
                changes,
                today: self.today(),
                detail_generation: Some(detail_generation),
                project_generation,
            },
            cx,
        );
        cx.notify();
    }

    // A pending write may change the revision needed by the next save.
    fn awaits_change_of_page(&self) -> bool {
        matches!(self.model.route, Route::Detail(_))
            && (!self.pending_detail_saves.is_empty()
                || self.unanswered_changes.iter().any(|t| self.is_page_of(t)))
    }

    fn is_page_of(&self, (project, uid): &(String, String)) -> bool {
        matches!(&self.model.route, Route::Detail(open)
            if *project == open.project_id && *uid == open.uid)
    }

    // What had to wait for the answers to earlier changes. Returns why it was not sent.
    fn continue_detail_save(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        if self.awaits_change_of_page() {
            return None;
        }
        let editor = self.detail_editor.as_mut()?;
        let latest = editor.conflict.as_ref().map(|c| c.latest_detail.is_some());
        if let Some((changes, pending)) = self.queued_detail_save.take() {
            if latest.is_some() {
                let reason = "Task was modified externally; reload or keep your edits.";
                self.show_toast(reason, true, cx);
                return Some(reason.into());
            }
            let revision = editor.base_revision.clone();
            self.send_detail_update(changes, pending, revision, cx);
        } else if let Some(pending) = editor
            .pending_keep_mine
            .take_if(|pending| latest != Some(false) && self.detail_fetched_gen >= pending.min_gen)
        {
            let shown_matches = pending.shown_revision.is_none_or(|shown| {
                editor.conflict.as_ref().is_none_or(|conflict| {
                    conflict
                        .latest_detail
                        .as_ref()
                        .is_some_and(|detail| detail.revision == shown)
                })
            });
            if shown_matches {
                self.keep_mine_detail_edits(window, cx);
            }
        }
        None
    }

    // After its project was read, the cache already holds the newest copy of the task.
    fn redraw_active_detail(&mut self, cx: &mut Context<Self>) {
        self.reload_active_detail(false, false, cx);
    }

    fn refresh_active_detail(&mut self, force_reload: bool, cx: &mut Context<Self>) -> Option<u64> {
        self.reload_active_detail(force_reload, true, cx)
    }

    fn reload_active_detail(
        &mut self,
        force_reload: bool,
        fetch: bool,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let Route::Detail(task_ref) = self.model.route.clone() else {
            return None;
        };
        let generation = self.model.next_detail_gen();
        let fetched = self.load_detail(task_ref, generation, fetch);
        if force_reload {
            let snapshot = self
                .detail_editor
                .as_ref()
                .map(|editor| editor.capture_input_snapshot(cx));
            self.detail_force_reload = fetched.then_some(PendingDetailReload {
                min_gen: generation,
                snapshot,
            });
            if let Some(editor) = self.detail_editor.as_mut() {
                editor.pending_keep_mine = None;
            }
        }
        cx.notify();
        fetched.then_some(generation)
    }

    fn sync_detail_can_undo_from_snapshot(&mut self, project_id: &str) {
        if let Some(can_undo) = self.model.project_snapshot(project_id).map(|p| p.can_undo)
            && let Some(editor) = self.detail_editor.as_mut()
            && editor.detail.project.id == project_id
        {
            editor.detail.can_undo = can_undo;
        }
    }

    fn sync_snapshot_can_undo(&mut self, project_id: &str, can_undo: bool) {
        if let Some(proj) = self
            .model
            .snapshot
            .projects
            .iter_mut()
            .find(|p| p.project.id == project_id)
        {
            proj.can_undo = can_undo;
        }
    }

    // Explicitly deactivate the previous mutually exclusive guard before activating the next.
    fn swap_route_context(
        &mut self,
        next_ctx: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.route_context = next_ctx;
        if let Some(guard) = self.route_context_guard.take() {
            guard.deactivate(cx);
        }
        let window_id = window.window_handle().window_id();
        self.route_context_guard = self
            .shortcuts
            .activate_context(window_id, next_ctx, cx)
            .ok();
    }

    pub fn toggle_group(&mut self, group_id: &str, cx: &mut Context<Self>) {
        self.model.toggle_group(group_id);
        cx.notify();
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_drag = None;
        self.model.sidebar_collapsed = !self.model.sidebar_collapsed;
        self.prefs.sidebar_collapsed = self.model.sidebar_collapsed;
        self.save_prefs(cx);
        cx.notify();
    }

    fn start_sidebar_resize(&mut self, start_x: f32, cx: &mut Context<Self>) {
        self.sidebar_drag = Some((start_x, f32::from(self.prefs.sidebar_width)));
        cx.notify();
    }

    fn update_sidebar_resize(
        &mut self,
        current_x: f32,
        viewport_width: f32,
        cx: &mut Context<Self>,
    ) {
        let Some((start_x, start_w)) = self.sidebar_drag else {
            return;
        };
        let target =
            (start_w + (current_x - start_x)).min(Self::max_sidebar_width_for(viewport_width));
        let next = clamp_sidebar_width(target);
        if next != self.prefs.sidebar_width {
            self.prefs.sidebar_width = next;
            cx.notify();
        }
    }

    fn finish_sidebar_resize(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_drag.take().is_some() {
            self.save_prefs(cx);
            cx.notify();
        }
    }

    fn max_sidebar_width_for(viewport_width: f32) -> f32 {
        if viewport_width.is_finite() && viewport_width > 0.0 {
            (viewport_width - 360.0)
                .clamp(f32::from(MIN_SIDEBAR_WIDTH), f32::from(MAX_SIDEBAR_WIDTH))
        } else {
            f32::from(MAX_SIDEBAR_WIDTH)
        }
    }

    fn set_sidebar_width(&mut self, target: f32, viewport_width: f32, cx: &mut Context<Self>) {
        let next = clamp_sidebar_width(target.min(Self::max_sidebar_width_for(viewport_width)));
        if next != self.prefs.sidebar_width {
            self.prefs.sidebar_width = next;
            self.save_prefs(cx);
            cx.notify();
        }
    }

    fn adjust_sidebar_width(&mut self, delta: f32, viewport_width: f32, cx: &mut Context<Self>) {
        let target = f32::from(self.prefs.sidebar_width) + delta;
        self.set_sidebar_width(target, viewport_width, cx);
    }

    fn reset_sidebar_width(&mut self, cx: &mut Context<Self>) {
        self.sidebar_drag = None;
        if self.prefs.sidebar_width != DEFAULT_SIDEBAR_WIDTH {
            self.prefs.sidebar_width = DEFAULT_SIDEBAR_WIDTH;
            self.save_prefs(cx);
            cx.notify();
        }
    }

    pub fn toggle_eligible_filter(&mut self, cx: &mut Context<Self>) {
        self.model.filter.eligible_only = !self.model.filter.eligible_only;
        self.model.restart_selection();
        cx.notify();
    }

    pub fn toggle_show_terminal_filter(&mut self, cx: &mut Context<Self>) {
        self.model.filter.show_terminal = !self.model.filter.show_terminal;
        self.model.restart_selection();
        cx.notify();
    }

    pub fn cycle_priority_filter(&mut self, cx: &mut Context<Self>) {
        let available = self.model.available_priorities();
        self.model.filter.priority = match &self.model.filter.priority {
            None => available.first().cloned(),
            Some(cur) => available
                .iter()
                .position(|p| cadet_core::Priorities::eq_name(p.as_str(), cur.as_str()))
                .and_then(|idx| available.get(idx + 1).cloned()),
        };
        self.model.restart_selection();
        cx.notify();
    }

    pub fn cycle_tag_filter(&mut self, available: &[String], cx: &mut Context<Self>) {
        self.model.filter.tag = match &self.model.filter.tag {
            None => available.first().cloned(),
            Some(cur) => available
                .iter()
                .position(|t| t == cur)
                .and_then(|idx| available.get(idx + 1).cloned()),
        };
        self.model.restart_selection();
        cx.notify();
    }

    pub fn clear_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.model.filter.clear();
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.model.restart_selection();
        self.focus_handle.focus(window, cx);
        self.remember_root_focus();
        cx.notify();
    }

    pub fn cycle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = self.prefs.theme_mode.cycle();
        self.set_theme_mode(next, Some(window), cx);
    }

    pub fn set_theme_mode(
        &mut self,
        mode: ThemeMode,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.prefs.theme_mode = mode;
        self.model.theme_mode = mode;
        let appearance = window
            .map(|w| w.appearance())
            .unwrap_or_else(|| cx.window_appearance());
        self.palette = apply_theme(mode, appearance, cx);
        self.save_prefs(cx);
        cx.notify();
    }

    pub fn sync_appearance(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.prefs.theme_mode == ThemeMode::System {
            self.palette = apply_theme(self.prefs.theme_mode, window.appearance(), cx);
            cx.notify();
        }
    }

    pub fn change_list_items(&mut self, change: ListChange, cx: &mut Context<Self>) {
        self.prefs.list = self.prefs.list.changed(change);
        self.prefs.list_edited = true;
        self.save_prefs(cx);
        cx.notify();
    }

    pub fn open_legend(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.snapshot_page_focus(window, cx);
        self.shortcuts.open_legend_sheet(window, cx);
    }

    pub fn open_preferences(&mut self, cx: &mut Context<Self>) {
        self.open_settings(None, cx);
    }

    pub fn open_source_settings(&mut self, name: Option<String>, cx: &mut Context<Self>) {
        self.open_settings(Some(SettingsTarget::Source(name)), cx);
    }

    pub fn settings_view(&self) -> Option<Entity<SettingsWindow>> {
        self.settings_controller.active_view()
    }

    pub fn request_save_source(&mut self, form: SourceForm, cx: &mut Context<Self>) -> SaveClaim {
        let claim = SaveClaim::default();
        let status = self.send_worker(WorkerCommand::SaveSource {
            form,
            claim: claim.clone(),
        });
        if status == WorkerEnqueue::Enqueued {
            self.source_saves.push_back(claim.clone());
        }
        cx.notify();
        claim
    }

    pub fn request_remove_source(&mut self, name: String, cx: &mut Context<Self>) {
        self.send_worker(WorkerCommand::RemoveSource(name));
        cx.notify();
    }

    fn settings_data(&self) -> SettingsData {
        let mut project_counts = HashMap::new();
        let mut source_projects: HashMap<String, Vec<SourceProjectInfo>> = HashMap::new();
        for project in &self.model.snapshot.projects {
            if let Some(source) = &project.project.source {
                *project_counts.entry(source.clone()).or_default() += 1;
                source_projects
                    .entry(source.clone())
                    .or_default()
                    .push(SourceProjectInfo {
                        name: project.short_name(),
                        storage: project.remote.as_ref().and_then(|remote| remote.storage),
                        access: project
                            .remote
                            .as_ref()
                            .map_or(cadet_sources::ProjectAccess::Listed, |remote| remote.access),
                    });
            }
        }
        SettingsData {
            list: Some(ListSettings {
                items: self.prefs.list.clone(),
                choices: field_choices(&self.model.snapshot.projects, &self.prefs.list.fields),
                notice: self.prefs_notice.as_ref().map(|notice| {
                    if self.prefs.save_blocked {
                        format!(
                            "{}. Choices made here are lost when Cadet quits.",
                            notice.trim_end()
                        )
                    } else {
                        notice.clone()
                    }
                }),
            }),
            theme_mode: self.prefs.theme_mode,
            persistence_notice: self.shortcuts.persistence_notice(),
            global_error: self.shortcuts.global_activator_notice(),
            sources: Some(SourceList {
                states: self.model.sources.clone(),
                error: self.model.snapshot.sources_error.clone(),
                project_counts,
                source_projects,
            }),
        }
    }

    fn open_settings(&mut self, target: Option<SettingsTarget>, cx: &mut Context<Self>) {
        let weak_set = cx.weak_entity();
        let weak_hints = cx.weak_entity();
        let weak_list = cx.weak_entity();
        let save = cx.weak_entity();
        let remove = cx.weak_entity();
        let refresh = cx.weak_entity();
        let callbacks = SettingsCallbacks {
            data: cx.new(|_| self.settings_data()),
            set_theme_mode: std::rc::Rc::new(move |mode, app| {
                let _ = weak_set.update(app, |this, cx| {
                    this.set_theme_mode(mode, None, cx);
                });
            }),
            set_hints_enabled: std::rc::Rc::new(move |enabled, app| {
                let _ = weak_hints.update(app, |this, cx| {
                    this.prefs.hints_enabled = enabled;
                    this.save_prefs(cx);
                });
            }),
            change_list: Rc::new(move |change, app| {
                let _ = weak_list.update(app, |this, cx| this.change_list_items(change, cx));
            }),
            source_actions: SourceActions {
                save: Rc::new(move |form, app| {
                    save.update(app, |w, cx| w.request_save_source(form, cx))
                        .ok()
                }),
                remove: Rc::new(move |name, app| {
                    remove
                        .update(app, |w, cx| w.request_remove_source(name, cx))
                        .is_ok()
                }),
                refresh: Rc::new(move |name, app| {
                    let _ = refresh.update(app, |w, cx| w.refresh_source_now(name, cx));
                }),
            },
        };
        self.settings_controller.open_or_focus(
            self.shortcuts.registry.clone(),
            callbacks,
            target,
            cx,
        );
    }

    fn create_project_options(&self) -> Vec<CreateProjectOption> {
        self.model
            .snapshot
            .projects
            .iter()
            .map(|proj| CreateProjectOption {
                id: proj.project.id.clone(),
                name: proj.display_name(),
                prefix: proj
                    .prefix()
                    .map(str::to_string)
                    .unwrap_or_else(|| proj.project.id.clone()),
                backend: proj.project.backend,
                config: proj.config.clone(),
                error: proj.error.clone().or_else(|| {
                    self.model
                        .capability_block(&proj.project.id, Capability::Create)
                }),
                existing_tags: self.model.project_tags(&proj.project.id),
            })
            .collect()
    }

    fn sync_quick_create_projects(&self, cx: &mut Context<Self>) {
        if let Some(view) = self.quick_create_view() {
            let projects = self.create_project_options();
            view.update(cx, |v, cx| v.sync_projects(projects, cx));
        }
    }

    pub fn open_quick_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_create(None, window, cx);
    }

    pub fn open_sub_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.refuse_detail_change(cx) {
            return;
        }
        let Some(editor) = &self.detail_editor else {
            return;
        };
        let proj_id = editor.detail.project.id.clone();
        if self.refuse_capability(&proj_id, Capability::Create, cx)
            || self.refuse_capability(&proj_id, Capability::ChangeParent, cx)
        {
            return;
        }
        let Some(editor) = &self.detail_editor else {
            return;
        };
        let task = &editor.detail.task;
        self.open_create(
            Some(crate::views::create::DraftParent {
                project_id: editor.detail.project.id.clone(),
                uid: task.uid.clone(),
                key: task.key.clone(),
                title: task.title.clone(),
            }),
            window,
            cx,
        );
    }

    fn open_create(
        &mut self,
        parent: Option<crate::views::create::DraftParent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active) = &self.active_quick_create
            && let Some(view) = active.view.upgrade()
        {
            let title_input = view.read(cx).title_input().clone();
            title_input.update(cx, |input, cx| input.focus(window, cx));
            return;
        }
        if !self.model.workspace_loaded {
            self.pending_quick_create_on_load = true;
            return;
        }
        let projects = self.create_project_options();
        if projects.is_empty() {
            self.show_toast(
                "No projects registered. Run `cadet project add` first.",
                true,
                cx,
            );
            return;
        }
        self.snapshot_page_focus(window, cx);

        let default_project_id = if let Some(parent) = &parent {
            parent.project_id.clone()
        } else {
            match &self.model.nav {
                NavTarget::Project(id) if projects.iter().any(|p| p.id == *id) => id.clone(),
                _ => self
                    .model
                    .snapshot
                    .default_project
                    .as_ref()
                    .filter(|id| projects.iter().any(|p| p.id == **id && p.error.is_none()))
                    .cloned()
                    .or_else(|| {
                        projects
                            .iter()
                            .find(|p| p.error.is_none())
                            .map(|p| p.id.clone())
                    })
                    .or_else(|| {
                        self.model
                            .snapshot
                            .default_project
                            .as_ref()
                            .filter(|id| projects.iter().any(|p| p.id == **id))
                            .cloned()
                    })
                    .unwrap_or_else(|| projects[0].id.clone()),
            }
        };

        let weak_submit = cx.weak_entity();
        let weak_dismiss = cx.weak_entity();
        let view_slot: Rc<RefCell<Option<WeakEntity<QuickCreateView>>>> =
            Rc::new(RefCell::new(None));
        let view_slot_dismiss = Rc::clone(&view_slot);
        let (_, view) = open_quick_create_modal(
            CreateContext {
                registry: self.shortcuts.registry.clone(),
                palette: self.palette,
                projects,
                default_project_id,
                global_due_default: self.model.snapshot.global_due_default.clone(),
                today: self.today(),
            },
            move |project_id, draft, create_more, _, app| {
                let _ = weak_submit.update(app, |this, cx| {
                    if let Some(reason) = this
                        .model
                        .capability_block(&project_id, Capability::Create)
                        .or_else(|| {
                            draft.parent.as_ref().and_then(|_| {
                                this.model
                                    .capability_block(&project_id, Capability::ChangeParent)
                            })
                        })
                    {
                        this.fail_quick_create(reason, cx);
                        return;
                    }
                    let generation = this.request_create_task(project_id, draft, cx);
                    if let Some(active) = this.active_quick_create.as_mut() {
                        active.in_flight = Some((generation, create_more));
                    }
                });
            },
            move |app| {
                let weak_dismiss = weak_dismiss.clone();
                let target_view = view_slot_dismiss.borrow().clone();
                app.defer(move |app| {
                    let _ = weak_dismiss.update(app, |this, cx| {
                        let matches = target_view.as_ref().is_none_or(|tv| {
                            this.active_quick_create
                                .as_ref()
                                .is_some_and(|a| a.view.entity_id() == tv.entity_id())
                        });
                        if matches {
                            this.active_quick_create = None;
                            cx.notify();
                        }
                    });
                });
            },
            window,
            cx,
        );
        if let Some(parent) = parent {
            view.update(cx, |form, cx| form.set_parent(parent, cx));
        }
        *view_slot.borrow_mut() = Some(view.downgrade());
        self.active_quick_create = Some(ActiveQuickCreate {
            view: view.downgrade(),
            in_flight: None,
        });
    }

    // Deferred, because the form is still handling the submit that this answers.
    fn fail_quick_create(&self, reason: String, cx: &mut Context<Self>) {
        if let Some(view) = self.quick_create_view() {
            let handle = self.window_handle;
            let focus = self.leaving.is_none();
            cx.defer(move |app| {
                let _ = handle.update(app, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        view.handle_create_error(reason, focus, window, cx)
                    });
                });
            });
        }
    }

    pub fn quick_create_view(&self) -> Option<Entity<QuickCreateView>> {
        self.active_quick_create
            .as_ref()
            .and_then(|active| active.view.upgrade())
    }

    pub fn set_external_editor_override(&mut self, cmd: Option<Option<String>>) {
        self.external_editor_override = cmd;
    }

    #[cfg(test)]
    pub fn set_lock_busy_notify_after(&mut self, delay: Duration) {
        self.external_edits.borrow_mut().lock_busy_notify_after = delay;
    }

    pub fn handle_global_quick_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.activate(true);
        window.activate_window();
        self.open_quick_create(window, cx);
    }

    pub fn open_external_editor(&mut self, task: &TaskRef, cx: &mut Context<Self>) {
        if let Some(proj) = self.model.project_snapshot(&task.project_id)
            && proj.project.backend != BackendKind::Markdown
        {
            self.show_toast(
                "External editor is only available for Markdown tasks.",
                false,
                cx,
            );
            return;
        }
        let (watched_for_task, watched_dirs) = {
            let store = self.external_edits.borrow();
            let for_task: Vec<(Draft, TaskText)> = store
                .edits
                .values()
                .filter(|e| e.project_id == task.project_id && e.uid == task.uid)
                .map(|e| (e.draft.clone(), e.original.clone()))
                .collect();
            let dirs: Vec<PathBuf> = store
                .edits
                .values()
                .map(|e| e.draft.dir().to_path_buf())
                .collect();
            (for_task, dirs)
        };
        self.send_worker(WorkerCommand::PrepareExternalEdit {
            project_id: task.project_id.clone(),
            uid: task.uid.clone(),
            watched_for_task,
            watched_dirs,
        });
        cx.notify();
    }

    fn handle_draft_watch_event(&mut self, event: DraftWatchEvent, cx: &mut Context<Self>) {
        match event {
            DraftWatchEvent::ReadyToMerge {
                draft_path,
                project_id,
                uid,
                edited,
            } => {
                let (original, use_memory_base, draft) = {
                    let mut store = self.external_edits.borrow_mut();
                    let Some(edit) = store.edits.get_mut(&draft_path) else {
                        store
                            .draft_watcher
                            .finish_merge(&draft_path, MergeOutcome::Failed);
                        store.draft_watcher.ack_event();
                        return;
                    };
                    edit.prepare_retry(&edited);
                    let tuple = (
                        edit.original.clone(),
                        edit.use_memory_base,
                        edit.draft.clone(),
                    );
                    store.window_merging.insert(draft_path.clone());
                    tuple
                };
                let generation = self.model.next_project_gen(&project_id);
                let today = self.today();
                self.send_worker(WorkerCommand::MergeExternalEdit {
                    draft_path,
                    project_id,
                    uid,
                    original,
                    use_memory_base,
                    draft,
                    edited,
                    generation,
                    today,
                });
                self.external_edits.borrow().draft_watcher.ack_event();
                cx.notify();
            }
            DraftWatchEvent::InvalidUtf8 { draft_path, .. } => {
                self.external_edits.borrow().draft_watcher.ack_event();
                self.show_toast(
                    format!(
                        "External edit is not valid UTF-8; kept in {}.",
                        draft_path.display()
                    ),
                    true,
                    cx,
                );
            }
        }
    }

    fn unwatch_gone_drafts(&mut self, gone: &[PathBuf]) {
        if gone.is_empty() {
            return;
        }
        let mut store = self.external_edits.borrow_mut();
        for path in gone {
            if let Some(removed) = store.edits.remove(path) {
                store.draft_watcher.unwatch(path, removed.draft.dir());
            }
        }
    }

    fn launch_external_editor(&self, path: PathBuf, cx: &mut Context<Self>) {
        let editor_override = self.external_editor_override.clone();
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let res = match editor_override {
                Some(custom) => open_in_external_editor_with_env(&path, custom.as_deref()),
                None => open_in_external_editor(&path),
            };
            let _ = tx.send_blocking(res);
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Err(err)) = rx.recv().await {
                let _ = weak.update(cx, |this, cx| {
                    this.show_toast(err, true, cx);
                });
            }
        })
        .detach();
    }

    pub fn request_create_task(
        &mut self,
        project_id: String,
        draft: CreateDraft,
        cx: &mut Context<Self>,
    ) -> u64 {
        if self.model.project_snapshot(&project_id).is_some()
            && (self.refuse_capability(&project_id, Capability::Create, cx)
                || (draft.parent.is_some()
                    && self.refuse_capability(&project_id, Capability::ChangeParent, cx)))
        {
            return 0;
        }
        let generation = self.model.next_project_gen(&project_id);
        let today = self.today();
        let title = draft.title.trim().to_string();
        let status = self.send_task_change(
            WorkerCommand::CreateTask {
                project_id: project_id.clone(),
                draft,
                today,
                generation,
            },
            cx,
        );
        if status == WorkerEnqueue::Enqueued && !title.is_empty() {
            self.pending_create_titles
                .insert((project_id, generation), title);
        }
        cx.notify();
        generation
    }

    // Everything the user can see: local projects and every source.
    pub fn request_refresh_workspace(&mut self, cx: &mut Context<Self>) {
        self.task_sync.try_now(RetryTargets::All);
        self.load_workspace(cx);
        self.refresh_sources(Duration::ZERO, cx);
    }

    fn load_workspace(&mut self, cx: &mut Context<Self>) {
        let generation = self.model.next_workspace_gen();
        let today = self.today();
        self.send_worker(WorkerCommand::RefreshWorkspace { generation, today });
        cx.notify();
    }

    fn check_sources(&mut self, settings_changed: bool, cx: &mut Context<Self>) {
        if settings_changed {
            self.ask_sources_again();
            self.load_workspace(cx);
        } else if self.was_active {
            self.refresh_sources(SOURCE_INTERVAL, cx);
        }
    }

    // The next workspace load asks every source whose settings may have changed.
    fn ask_sources_again(&mut self) {
        for state in &mut self.model.sources {
            state.asked_at = None;
            state.ask_again = state.asking;
        }
        self.remote_projects_asked.clear();
    }

    fn refresh_sources(&mut self, min_age: Duration, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let is_due = |asked: Option<Instant>| {
            asked.is_none_or(|asked| now.saturating_duration_since(asked) >= min_age)
        };
        let sources: Vec<String> = self
            .model
            .sources
            .iter()
            .filter(|state| state.source.config.is_ok() && !state.asking && is_due(state.asked_at))
            .map(|state| state.source.name.clone())
            .collect();
        for name in sources {
            self.request_refresh_source(&name, cx);
        }
        let projects: Vec<_> = self
            .model
            .snapshot
            .projects
            .iter()
            .filter(|p| p.remote.is_some() && p.project.source.is_none())
            .map(|p| (p.project.id.clone(), p.project.location()))
            .filter(|(id, location)| {
                is_due(
                    self.remote_projects_asked
                        .get(id)
                        .and_then(|(previous, asked)| (previous == location).then_some(*asked)),
                )
            })
            .collect();
        for (id, location) in projects {
            self.remote_projects_asked
                .insert(id.clone(), (location, now));
            self.request_refresh_project(&id, cx);
        }
    }

    pub fn request_refresh_source(&mut self, name: &str, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let today = self.today();
        let Some(state) = self.model.source_state_mut(name) else {
            return;
        };
        if state.asking || state.source.config.is_err() {
            return;
        }
        state.asked_at = Some(now);
        let sent = self.send_worker(WorkerCommand::RefreshSource {
            name: name.to_string(),
            today,
        });
        if let Some(state) = self.model.source_state_mut(name) {
            state.asking = sent != WorkerEnqueue::Shutdown;
        }
        cx.notify();
    }

    fn handle_source_refreshed(
        &mut self,
        name: &str,
        requested: bool,
        result: Result<SourceLoad, RemoteProblem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.model.source_state_mut(name) else {
            return;
        };
        if requested {
            state.asking = false;
        }
        if std::mem::take(&mut state.ask_again) {
            state.asked_at = None;
            self.request_refresh_source(name, cx);
            return;
        }
        match result {
            Ok(load) => {
                self.model.pinned_project = self.project_with_unsaved_text();
                let listed: Vec<String> = load
                    .projects
                    .iter()
                    .filter(|p| p.remote.as_ref().is_some_and(|remote| remote.listed))
                    .map(|p| p.project.id.clone())
                    .collect();
                self.model.apply_source_load(load);
                for id in listed {
                    self.request_refresh_project(&id, cx);
                }
                self.refresh_local_dependents_of_authority(
                    &cadet_core::DependencyAuthority::Source(name.to_string()),
                    &HashSet::new(),
                    cx,
                );
            }
            Err(problem) => {
                state.problem = Some(problem);
                self.model.refresh_all_pending_changes();
                self.refresh_local_dependents_of_authority(
                    &cadet_core::DependencyAuthority::Source(name.to_string()),
                    &HashSet::new(),
                    cx,
                );
            }
        }
        self.invalidate_stale_remote_undo_dialog(window, cx);
    }

    fn refresh_local_dependents_of_authority(
        &mut self,
        authority: &cadet_core::DependencyAuthority,
        skip_ids: &HashSet<String>,
        cx: &mut Context<Self>,
    ) {
        let local_ids: Vec<String> = self
            .model
            .snapshot
            .projects
            .iter()
            .filter(|snap| {
                snap.project.backend != cadet_registry::BackendKind::Remote
                    && !skip_ids.contains(&snap.project.id)
            })
            .filter(|snap| {
                snap.tasks.iter().any(|row| {
                    row.summary.depends_on.iter().any(|raw| {
                        cadet_core::DependencyLink::parse(raw)
                            .is_some_and(|link| &link.authority == authority)
                    })
                })
            })
            .map(|snap| snap.project.id.clone())
            .collect();
        if local_ids.is_empty() {
            return;
        }
        let today = self.today();
        let mut active_local_affected = false;
        for dep_id in local_ids {
            if matches!(&self.model.route, Route::Detail(r) if r.project_id == dep_id) {
                active_local_affected = true;
            }
            let generation = self.model.next_project_gen(&dep_id);
            self.send_worker(WorkerCommand::RefreshProject {
                project_id: dep_id,
                generation,
                today,
            });
        }
        if active_local_affected {
            self.refresh_active_detail(false, cx);
        }
        cx.notify();
    }

    fn project_with_unsaved_text(&self) -> Option<String> {
        self.detail_editor
            .as_ref()
            .filter(|editor| editor.is_dirty())
            .map(|editor| editor.detail.project.id.clone())
    }

    // Tells the user why a change cannot be made, and says whether it was refused.
    fn refuse_change(&mut self, project_id: &str, cx: &mut Context<Self>) -> bool {
        let block = self.model.edit_block(project_id);
        if let Some(reason) = &block {
            self.show_toast(reason.clone(), true, cx);
        }
        block.is_some()
    }

    fn refuse_capability(
        &mut self,
        project_id: &str,
        capability: Capability,
        cx: &mut Context<Self>,
    ) -> bool {
        let block = self.model.capability_block(project_id, capability);
        if let Some(reason) = &block {
            self.show_toast(reason.clone(), true, cx);
        }
        block.is_some()
    }

    fn refuse_detail_change(&mut self, cx: &mut Context<Self>) -> bool {
        match &self.model.route {
            Route::Detail(task) => self.refuse_change(&task.project_id.clone(), cx),
            Route::List => false,
        }
    }

    // Closes or quits, now or once nothing would be lost without the user knowing.
    pub fn leave(&mut self, how: Leave, window: &mut Window, cx: &mut Context<Self>) {
        if self.may_leave(how, window, cx) {
            self.leave_now(how, window, cx);
        }
    }

    // `false` means that the window stays for now and goes by itself when it can.
    fn may_leave(&mut self, how: Leave, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let escalating_to_quit = self
            .leaving
            .as_ref()
            .is_some_and(|l| l.how < how && how == Leave::Quit);
        if how == Leave::Quit && (self.leaving.is_none() || escalating_to_quit) {
            self.external_edits.borrow().draft_watcher.flush_all_sync();
        }
        if let Some(leaving) = self.leaving.as_mut() {
            if leaving.how < how {
                leaving.how = how;
                self.close_leave_dialog(window, cx);
            }
        } else if self.has_unsent_text(cx) || self.changes_on_their_way() > 0 {
            let tick = cx.spawn_in(window, async move |weak, cx| {
                loop {
                    cx.background_executor().timer(LEAVE_TICK).await;
                    let ticked = update_here(&weak, cx, |this, window, cx| {
                        if let Some(leaving) = this.leaving.as_mut() {
                            leaving.waited = true;
                        }
                        this.continue_leaving(window, cx);
                    });
                    if ticked.is_none() {
                        break;
                    }
                }
            });
            self.leaving = Some(Leaving {
                how,
                drops_text: false,
                failure: None,
                dialog: None,
                waited: false,
                _tick: tick,
            });
        } else {
            return true;
        }
        let weak = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            let _ = weak.update(cx, |this, cx| this.continue_leaving(window, cx));
        });
        false
    }

    fn leave_now(&mut self, how: Leave, window: &mut Window, cx: &mut Context<Self>) {
        self.leaving = None;
        window.remove_window();
        if how == Leave::Quit {
            cx.quit();
        }
    }

    pub fn leave_dialog(&self) -> Option<&Entity<LeaveDialog>> {
        let dialog = self.leaving.as_ref()?.dialog.as_ref();
        dialog.map(|(view, _)| view)
    }

    fn close_leave_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dialog = self.leaving.as_mut().and_then(|l| l.dialog.take());
        if let Some((_, close)) = dialog {
            close(window, cx);
        }
    }

    // Text in the open task or a form that no save on its way carries.
    fn has_unsent_text(&self, cx: &App) -> bool {
        let mut saves: Vec<_> = self.pending_detail_saves.iter().collect();
        saves.sort_by_key(|(generation, _)| **generation);
        let queued = self.queued_detail_save.iter().map(|(_, pending)| pending);
        let sent: Vec<_> = saves
            .into_iter()
            .map(|(_, save)| save)
            .chain(queued)
            .collect();
        let in_task = self
            .detail_editor
            .as_ref()
            .is_some_and(|editor| editor.has_unsent_edits(&sent, cx));
        in_task || self.unsent_create_form(cx).is_some() || self.unsent_source_form(cx).is_some()
    }

    fn unsent_create_form(&self, cx: &App) -> Option<Entity<QuickCreateView>> {
        self.active_quick_create.as_ref().and_then(|active| {
            let view = active.view.upgrade()?;
            let v = view.read(cx);
            let allows =
                !matches!(active.in_flight, Some((_, false))) || v.failed_draft_count() > 0;
            (allows && v.has_text(cx)).then_some(view)
        })
    }

    // Changes that are made in two steps, and are still at the first.
    fn unsent_changes(&self) -> usize {
        usize::from(self.queued_detail_save.is_some())
    }

    fn changes_on_their_way(&self) -> usize {
        let cancelled = self.source_saves.iter().filter(|c| c.is_cancelled());
        let unanswered = self
            .unanswered_writes
            .len()
            .saturating_sub(cancelled.count());
        let store = self.external_edits.borrow();
        unanswered
            + self.unsent_changes()
            + store.draft_watcher.in_flight_events()
            + store.headless_merges
    }

    fn unsent_source_form(&self, cx: &App) -> Option<Entity<SourcesView>> {
        self.settings_view()
            .map(|view| view.read(cx).sources_view().clone())
            .filter(|view| view.read(cx).has_text(cx))
    }

    fn continue_leaving(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(leaving) = self.leaving.as_ref() else {
            return;
        };
        let how = leaving.how;
        let unsent_text = self.has_unsent_text(cx);
        let total = self.changes_on_their_way();
        let step = if let Some(reason) = &leaving.failure {
            LeaveStep::Failed {
                reason: reason.clone(),
                text_kept: unsent_text,
            }
        } else if unsent_text && !leaving.drops_text {
            LeaveStep::Unsaved
        } else if total > 0 {
            if !leaving.waited && leaving.dialog.is_none() {
                return;
            }
            let waiting = (self.worker.waiting_writes() + self.unsent_changes()).min(total);
            LeaveStep::Waiting {
                waiting,
                sent: total - waiting,
            }
        } else {
            self.leave_now(how, window, cx);
            return;
        };
        match self.leave_dialog().cloned() {
            Some(view) => view.update(cx, |view, cx| view.set_step(step, cx)),
            None => self.ask_before_leaving(how, step, window, cx),
        }
    }

    fn ask_before_leaving(
        &mut self,
        how: Leave,
        step: LeaveStep,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.activate(true);
        window.activate_window();
        self.snapshot_page_focus(window, cx);
        let (weak_answer, weak_dismiss) = (cx.weak_entity(), cx.weak_entity());
        let shown: Rc<Cell<Option<EntityId>>> = Rc::default();
        let dismissed = Rc::clone(&shown);
        let (view, close) = open_leave_dialog(
            self.shortcuts.registry.clone(),
            self.palette,
            (how, step),
            move |answer, window, app| {
                let _ = weak_answer.update(app, |this, cx| {
                    this.answer_leaving(answer, window, cx);
                });
            },
            Rc::new(move |app| {
                let (weak, shown) = (weak_dismiss.clone(), dismissed.get());
                app.defer(move |app| {
                    let _ = weak.update(app, |this, _| {
                        if this.leave_dialog().map(Entity::entity_id) == shown {
                            this.leaving = None;
                        }
                    });
                });
            }),
            window,
            cx,
        );
        shown.set(Some(view.entity_id()));
        if let Some(leaving) = self.leaving.as_mut() {
            leaving.dialog = Some((view, close));
        }
    }

    fn answer_leaving(&mut self, answer: LeaveAnswer, window: &mut Window, cx: &mut Context<Self>) {
        let Some(step) = self.leave_dialog().map(|view| view.read(cx).step().clone()) else {
            return;
        };
        match (answer, step) {
            (LeaveAnswer::Stay, _) => {
                self.close_leave_dialog(window, cx);
                self.leaving = None;
            }
            (LeaveAnswer::Save, _) => self.save_before_leaving(window, cx),
            (LeaveAnswer::LeaveAnyway, LeaveStep::Waiting { .. }) => {
                self.worker.abandon_writes();
                if let Some(how) = self.leaving.as_ref().map(|leaving| leaving.how) {
                    self.leave_now(how, window, cx);
                }
            }
            (LeaveAnswer::LeaveAnyway, _) => {
                if let Some(leaving) = self.leaving.as_mut() {
                    leaving.drops_text = true;
                    leaving.failure = None;
                }
                self.continue_leaving(window, cx);
            }
        }
        cx.notify();
    }

    fn save_before_leaving(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(reason) = self.save_open_task(cx) {
            self.fail_leaving(reason, window, cx);
            return;
        }
        let source = self.unsent_source_form(cx);
        let form = self.unsent_create_form(cx);
        if source.is_none() && form.is_none() {
            self.continue_leaving(window, cx);
            return;
        }
        // A form hands what it holds to this window, which must not be in use then. The one for a
        // task hears of a refusal later still.
        let weak = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            if let Some(source) = source {
                source.update(cx, |view, cx| view.submit(false, cx));
                let refusal = source
                    .read(cx)
                    .refusal()
                    .map(|reason| format!("The source in Preferences was not saved: {reason}"));
                if let Some(reason) = refusal {
                    let _ = weak.update(cx, |this, cx| this.fail_leaving(reason, window, cx));
                    return;
                }
            }
            let Some(form) = form else {
                let _ = weak.update(cx, |this, cx| this.continue_leaving(window, cx));
                return;
            };
            let form_state = form.read(cx);
            if form_state.is_submitting() {
                let _ = weak.update(cx, |this, cx| {
                    this.fail_leaving(
                        "A task is still being created; wait for it to finish before leaving."
                            .to_string(),
                        window,
                        cx,
                    );
                });
                return;
            }
            if form_state.failed_draft_count() > 0 && !form_state.has_form_text(cx) {
                let _ = weak.update(cx, |this, cx| {
                    this.fail_leaving(
                        "Restore or dismiss the unsaved failed drafts before leaving.".to_string(),
                        window,
                        cx,
                    );
                });
                return;
            }
            form.update(cx, |form, cx| form.submit(window, cx));
            window.defer(cx, move |window, cx| {
                let refusal = form.read(cx).refusal().map(String::from);
                let _ = weak.update(cx, |this, cx| match refusal {
                    Some(reason) => this.fail_leaving(reason, window, cx),
                    None => this.continue_leaving(window, cx),
                });
            });
        });
    }

    fn fail_leaving(&mut self, reason: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(leaving) = self.leaving.as_mut() {
            leaving.failure = Some(reason);
        }
        self.continue_leaving(window, cx);
    }

    fn save_open_task(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let Some(editor) = self.detail_editor.as_mut().filter(|e| e.is_dirty()) else {
            return Ok(());
        };
        let no_fields_dirty = editor.custom_fields.values().all(|f| !f.is_dirty());
        let required = if editor.title_dirty && !editor.body_dirty && no_fields_dirty {
            Capability::EditTitle
        } else if editor.body_dirty && !editor.title_dirty && no_fields_dirty {
            Capability::EditDescription
        } else {
            Capability::Edit
        };
        if let Some(reason) = self
            .model
            .capability_block(&editor.detail.project.id, required)
        {
            return Err(reason);
        }
        if editor.conflict.is_some() {
            return Err(
                "The task was changed by someone else while you were typing. Go back and choose “Reload” or “Keep Mine”."
                    .into(),
            );
        }
        let revision = editor.base_revision.clone();
        let (changes, pending) = editor.collect_dirty_changes(cx)?;
        self.send_detail_update(changes, pending, revision, cx);
        Ok(())
    }

    pub fn request_refresh_project(&mut self, project_id: &str, cx: &mut Context<Self>) {
        let generation = self.model.next_project_gen(project_id);
        let today = self.today();
        self.send_worker(WorkerCommand::RefreshProject {
            project_id: project_id.to_string(),
            generation,
            today,
        });
        cx.notify();
    }

    pub fn request_move_task(
        &mut self,
        task_ref: TaskRef,
        target_state: String,
        cx: &mut Context<Self>,
    ) {
        self.move_to_state(task_ref, target_state, false, false, cx);
    }

    pub(crate) fn move_to_state(
        &mut self,
        task_ref: TaskRef,
        target_state: String,
        force: bool,
        require_terminal: bool,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_capability(&task_ref.project_id, Capability::ChangeState, cx) {
            return;
        }
        if self.ask_for_hold_reason(&task_ref, &target_state, cx) {
            return;
        }
        let generation = self.model.next_project_gen(&task_ref.project_id);
        let today = self.today();
        self.send_task_change(
            WorkerCommand::MoveTask {
                force,
                require_terminal,
                project_id: task_ref.project_id,
                uid: task_ref.uid,
                target_state,
                generation,
                today,
            },
            cx,
        );
        cx.notify();
    }

    pub fn request_complete_task(&mut self, task_ref: TaskRef, cx: &mut Context<Self>) {
        if self.refuse_capability(&task_ref.project_id, Capability::ChangeState, cx) {
            return;
        }
        let generation = self.model.next_project_gen(&task_ref.project_id);
        let today = self.today();
        self.send_task_change(
            WorkerCommand::CompleteTask {
                project_id: task_ref.project_id,
                uid: task_ref.uid,
                generation,
                today,
            },
            cx,
        );
        cx.notify();
    }

    pub fn request_delete_task(&mut self, task_ref: TaskRef, cx: &mut Context<Self>) -> u64 {
        if self.model.project_snapshot(&task_ref.project_id).is_some()
            && self.refuse_capability(&task_ref.project_id, Capability::Delete, cx)
        {
            return 0;
        }
        let generation = self.model.next_project_gen(&task_ref.project_id);
        let today = self.today();
        self.send_task_change(
            WorkerCommand::DeleteTask {
                project_id: task_ref.project_id,
                uid: task_ref.uid,
                generation,
                today,
            },
            cx,
        );
        cx.notify();
        generation
    }

    pub fn request_triage_update(
        &mut self,
        task_ref: TaskRef,
        changes: TaskChanges,
        cx: &mut Context<Self>,
    ) {
        self.change_task(task_ref, changes, TagChange::default(), cx);
    }

    pub fn request_priority_change(
        &mut self,
        task_ref: TaskRef,
        seen: Vec<Priority>,
        priority: Priority,
        cx: &mut Context<Self>,
    ) {
        let changes = TaskChanges {
            priority: Some(priority),
            ..Default::default()
        };
        self.change_task_as_seen(task_ref, changes, TagChange::default(), seen, cx);
    }

    pub fn request_tag_change(
        &mut self,
        task_ref: TaskRef,
        tags: TagChange,
        cx: &mut Context<Self>,
    ) {
        if !tags.is_empty() {
            self.change_task(task_ref, TaskChanges::default(), tags, cx);
        }
    }

    fn change_task(
        &mut self,
        task_ref: TaskRef,
        changes: TaskChanges,
        tags: TagChange,
        cx: &mut Context<Self>,
    ) {
        self.change_task_as_seen(task_ref, changes, tags, Vec::new(), cx);
    }

    fn change_task_as_seen(
        &mut self,
        task_ref: TaskRef,
        changes: TaskChanges,
        tags: TagChange,
        mut seen_priorities: Vec<Priority>,
        cx: &mut Context<Self>,
    ) {
        if changes.state.is_some()
            && self.refuse_capability(&task_ref.project_id, Capability::ChangeState, cx)
        {
            return;
        }
        if needed_edit(&changes, &tags)
            .is_some_and(|needed| self.refuse_capability(&task_ref.project_id, needed, cx))
        {
            return;
        }
        if let Some(priority) = changes.priority.clone()
            && !seen_priorities.is_empty()
        {
            let task = (task_ref.project_id.clone(), task_ref.uid.clone());
            let sent = self.model.sent_priorities.entry(task).or_default();
            seen_priorities.extend(sent.iter().cloned());
            sent.push(priority);
        }
        let project_generation = self.model.next_project_gen(&task_ref.project_id);
        let today = self.today();
        self.send_task_change(
            WorkerCommand::ChangeTask {
                project_id: task_ref.project_id,
                uid: task_ref.uid,
                changes,
                tags,
                seen_priorities,
                today,
                project_generation,
            },
            cx,
        );
        cx.notify();
    }

    pub fn request_undo_current(&mut self, cx: &mut Context<Self>) {
        if self.refuse_undo_for_now(None, cx) {
            return;
        }
        let Some(project_id) = self.model.undo_target_project() else {
            self.show_toast("No recently mutated project to undo.", false, cx);
            return;
        };
        self.request_undo_project(project_id, cx);
    }

    pub fn request_undo_project(&mut self, project_id: String, cx: &mut Context<Self>) {
        self.send_undo(project_id, None, cx);
    }

    // Behind a change that then fails, the undo would take back the one before it. In a smart
    // view the last change may be in any project.
    fn refuse_undo_for_now(&mut self, project_id: Option<&str>, cx: &mut Context<Self>) -> bool {
        let in_smart_view =
            self.model.route == Route::List && matches!(self.model.nav, NavTarget::Smart(_));
        let concerns = |id: &String| in_smart_view || Some(id.as_str()) == project_id;
        let message = if self.pending_undos.iter().any(concerns) {
            "The last undo is still running."
        } else if self.unanswered_writes.iter().flatten().any(concerns) {
            "Your last change is still being saved. Undo it once that is done."
        } else {
            return false;
        };
        self.show_toast(message, false, cx);
        true
    }

    fn send_undo(
        &mut self,
        project_id: String,
        agreed: Option<Box<UndoQuestion>>,
        cx: &mut Context<Self>,
    ) {
        if self.undo_question.is_some() {
            return;
        }
        if matches!(&self.model.route, Route::Detail(r) if r.project_id == project_id)
            && self.detail_has_unsaved_edits()
        {
            self.show_toast("Save or discard unsaved edits before undoing.", true, cx);
            return;
        }
        if let Some(reason) = self.model.undo_block(&project_id) {
            self.show_toast(reason, true, cx);
            return;
        }
        if let Some(proj) = self.model.project_snapshot(&project_id)
            && proj.project.backend != BackendKind::Markdown
            && !(proj.project.backend == BackendKind::Remote && proj.can_undo)
        {
            let msg = if proj.project.backend == BackendKind::Remote {
                if self.queue_enabled(&project_id) {
                    "Remote undo requires an individual server identity on a Markdown project. Use Take back in Task sync for changes waiting to be sent."
                } else {
                    "Remote undo is only available for Markdown-backed server projects with an individual server identity."
                }
            } else {
                "Undo is only supported for Markdown projects."
            };
            self.show_toast(msg, false, cx);
            return;
        }
        if self.refuse_undo_for_now(Some(&project_id), cx) {
            return;
        }
        let generation = self.model.next_project_gen(&project_id);
        let today = self.today();
        let status = self.send_worker(WorkerCommand::UndoProject {
            project_id: project_id.clone(),
            agreed,
            generation,
            today,
        });
        if status == WorkerEnqueue::Enqueued {
            self.pending_undos.insert(project_id);
        }
        cx.notify();
    }

    pub fn undo_dialog(&self) -> Option<&Entity<UndoDialog>> {
        self.undo_question.as_ref().map(|(view, _)| view)
    }

    fn dismiss_remote_undo_dialog(
        &mut self,
        affected_project: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let should_close = self.undo_question.as_ref().is_some_and(|(view, _)| {
            let q = view.read(cx).question();
            let Some(remote) = &q.remote else {
                return false;
            };
            match affected_project {
                None => true,
                Some(project_id) => remote.local_project_id == project_id,
            }
        });
        if should_close && let Some((_, close)) = self.undo_question.take() {
            close(window, cx);
            if !window.has_active_dialog(cx) {
                self.dialog_was_open = false;
                self.restore_keyboard_focus(window, cx);
            }
        }
    }

    fn invalidate_stale_remote_undo_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let stale_project = self.undo_question.as_ref().and_then(|(view, _)| {
            let remote = view.read(cx).question().remote.as_ref()?;
            let current = self.model.project_snapshot(&remote.local_project_id);
            let still_valid = self.model.undo_block(&remote.local_project_id).is_none()
                && current.is_some_and(|snap| remote.matches_snapshot(snap));
            (!still_valid).then(|| remote.local_project_id.clone())
        });
        if let Some(project_id) = stale_project {
            self.dismiss_remote_undo_dialog(Some(&project_id), window, cx);
        }
    }

    fn ask_about_undo(
        &mut self,
        project_id: String,
        question: UndoQuestion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The request made older answers about this project worthless.
        self.request_refresh_project(&project_id, cx);
        if self.leaving.is_some() || self.undo_question.is_some() {
            return;
        }
        self.snapshot_page_focus(window, cx);
        let agreed = Box::new(question.clone());
        let (weak_answer, weak_dismiss) = (cx.weak_entity(), cx.weak_entity());
        let dialog = open_undo_dialog(
            self.shortcuts.registry.clone(),
            self.palette,
            question,
            move |take_back, window, app| {
                let _ = weak_answer.update(app, |this, cx| {
                    if let Some((_, close)) = this.undo_question.take() {
                        close(window, cx);
                        if !window.has_active_dialog(cx) {
                            this.dialog_was_open = false;
                            this.restore_keyboard_focus(window, cx);
                        }
                        if take_back {
                            this.send_undo(project_id.clone(), Some(agreed.clone()), cx);
                        }
                    }
                });
            },
            Rc::new(move |app| {
                let weak = weak_dismiss.clone();
                app.defer(move |app| {
                    let _ = weak.update(app, |this, _| this.undo_question = None);
                });
            }),
            window,
            cx,
        );
        self.undo_question = Some(dialog);
    }

    fn show_undone(
        &mut self,
        project_id: &str,
        generation: u64,
        outcome: UndoOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let message = undone_message(&outcome);
        let is_warning = outcome.not_refreshed.is_some();
        let open_task = match &self.model.route {
            Route::Detail(task_ref) if task_ref.project_id == project_id => Some(&task_ref.uid),
            _ => None,
        };
        let open_task_is_gone = open_task.map(|uid| {
            let tasks = &outcome.snapshot.tasks;
            !is_warning && !tasks.iter().any(|row| row.summary.uid == *uid)
        });
        if self.apply_snapshot_and_refresh_dependents(generation, outcome.snapshot, window, cx) {
            self.sync_detail_can_undo_from_snapshot(project_id);
        }
        match open_task_is_gone {
            Some(false) => {
                self.refresh_active_detail(true, cx);
            }
            Some(true) => {
                self.pop_detail_internal(window, cx);
                self.scroll_selection_into_view();
                self.focus_handle.focus(window, cx);
            }
            None => {}
        }
        self.show_toast(message, is_warning, cx);
    }

    pub fn request_adopt_pending(&mut self, project_id: String, cx: &mut Context<Self>) {
        let generation = self.model.next_project_gen(&project_id);
        let today = self.today();
        self.send_worker(WorkerCommand::AdoptPending {
            project_id,
            generation,
            today,
        });
        cx.notify();
    }

    pub fn open_state_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.model.target_row(self.today()) else {
            return;
        };
        if self.refuse_capability(&row.project_id, Capability::ChangeState, cx) {
            return;
        }
        let cfg = self
            .model
            .project_snapshot(&row.project_id)
            .and_then(|p| p.config.clone());
        let allowed = cfg
            .as_ref()
            .map(|c| allowed_transitions(c, &row.summary.state))
            .unwrap_or_default();
        let task_ref = AppModel::task_ref(&row);
        let weak = cx.weak_entity();
        self.snapshot_page_focus(window, cx);
        open_state_picker(
            TriageContext {
                registry: self.shortcuts.registry.clone(),
                palette: self.palette,
            },
            row,
            cfg,
            allowed,
            move |target, _, app| {
                let _ = weak.update(app, |this, cx| {
                    this.request_move_task(task_ref.clone(), target, cx);
                });
            },
            window,
            cx,
        );
    }

    pub fn open_priority_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut row) = self.model.target_row(self.today()) else {
            return;
        };
        if self.refuse_capability(&row.project_id, Capability::EditPriority, cx) {
            return;
        }
        let task_ref = AppModel::task_ref(&row);
        row.summary.priority = self.model.shown_priority(&row);
        let seen = self.model.seen_priorities(&task_ref, &row.summary.priority);
        let priorities = self.model.project_priorities(&row.project_id);
        let weak = cx.weak_entity();
        self.snapshot_page_focus(window, cx);
        open_priority_picker(
            TriageContext {
                registry: self.shortcuts.registry.clone(),
                palette: self.palette,
            },
            row,
            priorities,
            move |priority, _, app| {
                let _ = weak.update(app, |this, cx| {
                    this.request_priority_change(task_ref.clone(), seen.clone(), priority, cx);
                });
            },
            window,
            cx,
        );
    }

    pub fn open_due_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.model.target_row(self.today()) else {
            return;
        };
        if self.refuse_capability(&row.project_id, Capability::Edit, cx) {
            return;
        }
        let task_ref = AppModel::task_ref(&row);
        let today = self.today();
        let weak = cx.weak_entity();
        self.snapshot_page_focus(window, cx);
        open_due_picker(
            TriageContext {
                registry: self.shortcuts.registry.clone(),
                palette: self.palette,
            },
            row,
            today,
            move |due, _, app| {
                let _ = weak.update(app, |this, cx| {
                    this.request_triage_update(
                        task_ref.clone(),
                        TaskChanges {
                            due: Some(due),
                            ..Default::default()
                        },
                        cx,
                    );
                });
            },
            window,
            cx,
        );
    }

    pub fn open_tag_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut row) = self.model.target_row(self.today()) else {
            return;
        };
        if self.refuse_capability(&row.project_id, Capability::EditTags, cx) {
            return;
        }
        let tags = self.model.project_tags(&row.project_id);
        let task_ref = AppModel::task_ref(&row);
        row.summary.tags = self.model.shown_tags(&row);
        let weak = cx.weak_entity();
        self.snapshot_page_focus(window, cx);
        open_tag_picker(
            TriageContext {
                registry: self.shortcuts.registry.clone(),
                palette: self.palette,
            },
            row,
            tags,
            move |change, _, app| {
                let _ = weak.update(app, |this, cx| {
                    this.request_tag_change(task_ref.clone(), change, cx);
                });
            },
            window,
            cx,
        );
    }

    pub fn open_delete_confirm(
        &mut self,
        task_ref: Option<TaskRef>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let row = match task_ref {
            Some(target) => self.model.detail_row(&target),
            None => self.model.target_row(self.today()),
        };
        let Some(row) = row else {
            return;
        };
        if self.refuse_capability(&row.project_id, Capability::Delete, cx) {
            return;
        }
        let target = AppModel::task_ref(&row);
        let weak = cx.weak_entity();
        self.snapshot_page_focus(window, cx);
        open_delete_confirm(
            TriageContext {
                registry: self.shortcuts.registry.clone(),
                palette: self.palette,
            },
            row,
            move |dialog_view, _, app| {
                let _ = weak.update(app, |this, cx| {
                    let generation = this.request_delete_task(target.clone(), cx);
                    this.active_delete_dialog = Some((generation, dialog_view));
                });
            },
            window,
            cx,
        );
    }

    pub fn dispatch_window_command(
        &mut self,
        cmd: WindowCommand,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.sync_page_open && matches!(cmd, WindowCommand::List(_) | WindowCommand::Detail(_)) {
            if matches!(cmd, WindowCommand::Detail(DetailAction::BackToList))
                && let Some(window) = window
            {
                if is_cadet_control_context(window) {
                    self.focus_handle.focus(window, cx);
                    self.remember_root_focus();
                    cx.notify();
                } else {
                    self.set_sync_page(false, window, cx);
                }
            }
            return;
        }
        match cmd {
            WindowCommand::App(action) => self.handle_app_action(action, window, cx),
            WindowCommand::List(action) => self.handle_list_action(action, window, cx),
            WindowCommand::Detail(action) => self.handle_detail_action(action, window, cx),
            WindowCommand::Global(GlobalAction::QuickCapture) => {
                if let Some(w) = window {
                    self.handle_global_quick_capture(w, cx);
                } else {
                    let handle = self.window_handle;
                    cx.activate(true);
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |root, window, cx| {
                            if let Ok(root) = root.downcast::<Root>() {
                                let view = root.read(cx).view().clone();
                                if let Ok(cadet) = view.downcast::<CadetWindow>() {
                                    cadet.update(cx, |this, cx| {
                                        this.handle_global_quick_capture(window, cx);
                                    });
                                }
                            }
                        });
                    });
                }
            }
            WindowCommand::OpenSmartView(view) => {
                if let Some(w) = window {
                    self.select_nav(NavTarget::Smart(view), w, cx);
                }
            }
            WindowCommand::OpenProject(id) => {
                if let Some(w) = window {
                    self.select_nav(NavTarget::Project(id), w, cx);
                }
            }
            WindowCommand::OpenTask(task_ref) => {
                if let Some(w) = window {
                    self.push_detail(task_ref, w, cx);
                }
            }
            WindowCommand::AdoptPending(project_id) => {
                self.request_adopt_pending(project_id, cx);
            }
            WindowCommand::UndoProject(project_id) => {
                self.request_undo_project(project_id, cx);
            }
            WindowCommand::MoveTaskState { task, state } => {
                self.request_move_task(task, state, cx);
            }
            WindowCommand::SetTaskPriority {
                task,
                seen,
                priority,
            } => self.request_priority_change(task, seen, priority, cx),
            WindowCommand::MarkTaskDone(task) => {
                self.request_complete_task(task, cx);
            }
            WindowCommand::DeleteTask(task) => {
                if let Some(w) = window {
                    self.open_delete_confirm(Some(task), w, cx);
                }
            }
            WindowCommand::OpenExternalEditor(task) => {
                self.open_external_editor(&task, cx);
            }
            WindowCommand::AddSource => {
                self.open_settings(Some(SettingsTarget::NewSource), cx);
            }
            WindowCommand::EditSource(name) => self.open_source_settings(Some(name), cx),
            WindowCommand::RefreshSource(name) => self.refresh_source_now(&name, cx),
            WindowCommand::SetThemeMode(mode) => {
                self.set_theme_mode(mode, window, cx);
            }
        }
    }

    fn handle_app_action(
        &mut self,
        action: AppAction,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        match action {
            AppAction::CommandPalette => {
                if let Some(w) = window {
                    self.snapshot_page_focus(w, cx);
                    let shortcuts = Rc::clone(&self.shortcuts);
                    let palette = self.palette;
                    let weak_dismiss = cx.weak_entity();
                    let handle = w.window_handle();
                    // Defer so CadetWindow's update borrow releases before the palette reads CommandContext.
                    cx.defer(move |app| {
                        let _ = handle.update(app, |_, window, app| {
                            shortcuts.open_palette_sheet(
                                &palette,
                                window,
                                app,
                                move |window, app| {
                                    let _ = weak_dismiss.update(app, |this, cx| {
                                        if !window.has_active_dialog(cx) {
                                            this.dialog_was_open = false;
                                            this.restore_keyboard_focus(window, cx);
                                        }
                                    });
                                },
                            );
                        });
                    });
                }
            }
            AppAction::FocusSearch => {
                if let Some(w) = window {
                    if self.model.route != Route::List {
                        if self.detail_has_unsaved_edits() {
                            self.show_toast(
                                "Save or discard unsaved edits before leaving.",
                                true,
                                cx,
                            );
                            return;
                        }
                        self.pop_detail_internal(w, cx);
                    }
                    let window_id = w.window_handle().window_id();
                    self.shortcuts.interrupt_pending_chords(window_id, cx);
                    self.search_input.update(cx, |input, cx| input.focus(w, cx));
                    let search_focus = self.search_input.read(cx).focus_handle(cx);
                    self.remember_page_focus(&search_focus);
                    cx.notify();
                }
            }
            AppAction::NewTask => {
                if let Some(w) = window {
                    self.open_quick_create(w, cx);
                }
            }
            AppAction::Refresh => self.request_refresh_workspace(cx),
            AppAction::ToggleSidebar => self.toggle_sidebar(cx),
            AppAction::Undo => self.request_undo_current(cx),
            AppAction::CycleTheme => {
                if let Some(w) = window {
                    self.cycle_theme(w, cx);
                } else {
                    let next = self.prefs.theme_mode.cycle();
                    self.set_theme_mode(next, None, cx);
                }
            }
            AppAction::ShowLegend => {
                if let Some(w) = window {
                    self.open_legend(w, cx);
                }
            }
            AppAction::OpenPreferences => self.open_preferences(cx),
            AppAction::GoActive => {
                if let Some(w) = window {
                    self.select_nav(NavTarget::Smart(SmartView::Active), w, cx);
                }
            }
            AppAction::GoEligible => {
                if let Some(w) = window {
                    self.select_nav(NavTarget::Smart(SmartView::Eligible), w, cx);
                }
            }
            AppAction::GoOverdue => {
                if let Some(w) = window {
                    self.select_nav(NavTarget::Smart(SmartView::Overdue), w, cx);
                }
            }
            AppAction::GoAll => {
                if let Some(w) = window {
                    self.select_nav(NavTarget::Smart(SmartView::All), w, cx);
                }
            }
            proj_action => {
                if let Some(idx) = proj_action.project_index()
                    && let Some(project_id) = self
                        .model
                        .snapshot
                        .projects
                        .get(idx)
                        .map(|p| p.project.id.clone())
                    && let Some(w) = window
                {
                    self.select_nav(NavTarget::Project(project_id), w, cx);
                }
            }
        }
    }

    fn refuse_unconfirmed_task(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(gone) = self.model.unconfirmed_since() else {
            return false;
        };
        let message = format!("{gone} is no longer in this list. Select a task first.");
        self.show_toast(message, true, cx);
        true
    }

    fn handle_list_action(
        &mut self,
        action: ListAction,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if action.changes_task() && self.refuse_unconfirmed_task(cx) {
            return;
        }
        match action {
            ListAction::NextTask => {
                self.model.select_next();
                self.scroll_selection_into_view();
                cx.notify();
            }
            ListAction::PrevTask => {
                self.model.select_prev();
                self.scroll_selection_into_view();
                cx.notify();
            }
            ListAction::OpenDetail => {
                if let (Some(task_ref), Some(w)) = (self.model.selected_task().cloned(), window) {
                    self.push_detail(task_ref, w, cx);
                }
            }
            ListAction::SetState => {
                if let Some(w) = window {
                    self.open_state_picker(w, cx);
                }
            }
            ListAction::SetPriority => {
                if let Some(w) = window {
                    self.open_priority_picker(w, cx);
                }
            }
            ListAction::SetDue => {
                if let Some(w) = window {
                    self.open_due_picker(w, cx);
                }
            }
            ListAction::EditTags => {
                if let Some(w) = window {
                    self.open_tag_picker(w, cx);
                }
            }
            ListAction::MarkDone => {
                if let Some(task_ref) = self.model.selected_task().cloned() {
                    self.request_complete_task(task_ref, cx);
                }
            }
            ListAction::DeleteTask => {
                if let Some(w) = window {
                    self.open_delete_confirm(None, w, cx);
                }
            }
        }
    }

    fn handle_detail_action(
        &mut self,
        action: DetailAction,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        match action {
            DetailAction::BackToList => {
                if let Some(w) = window {
                    self.handle_detail_escape(w, cx);
                }
            }
            DetailAction::SetState => {
                if let Some(w) = window {
                    self.open_state_picker(w, cx);
                }
            }
            DetailAction::SetPriority => {
                if let Some(w) = window {
                    self.open_priority_picker(w, cx);
                }
            }
            DetailAction::SetDue => {
                if let Some(w) = window {
                    self.open_due_picker(w, cx);
                }
            }
            DetailAction::EditTags => {
                if let Some(w) = window {
                    self.open_tag_picker(w, cx);
                }
            }
            DetailAction::ToggleBodyEdit => {
                if let Some(w) = window {
                    self.toggle_detail_body_edit(w, cx);
                }
            }
            DetailAction::OpenExternalEditor => {
                if let Route::Detail(task_ref) = self.model.route.clone() {
                    self.open_external_editor(&task_ref, cx);
                }
            }
            DetailAction::MarkDone => {
                if let Route::Detail(task_ref) = self.model.route.clone() {
                    self.request_complete_task(task_ref, cx);
                }
            }
            DetailAction::DeleteTask => {
                if let (Route::Detail(task_ref), Some(w)) = (self.model.route.clone(), window) {
                    self.open_delete_confirm(Some(task_ref), w, cx);
                }
            }
        }
    }

    fn handle_worker_event(
        &mut self,
        event: WorkerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((project_id, generation)) = crate::task_changes::answered(&event)
            && self.model.pending_changes.finish(project_id, generation)
        {
            self.model.refresh_pending_changes(project_id);
            if self.queue_enabled(project_id) {
                self.task_sync.wake();
            }
        }
        let answers_request = !matches!(
            event,
            WorkerEvent::SourceWarning { .. }
                | WorkerEvent::SourceRefreshed {
                    requested: false,
                    ..
                }
        );
        if answers_request {
            self.active_requests = self.active_requests.saturating_sub(1);
        }
        if let WorkerEvent::ProjectUndone { project_id, .. } = &event {
            self.pending_undos.remove(project_id);
        }
        self.model.note_own_changes(event.own_changes());
        let selected = self.model.selected_task().cloned();
        let written_project = event.written_project().map(str::to_string);
        let is_internal_write_error = event.is_internal_write_error();
        let target_changed = matches!(
            event.task_write_error(),
            Some(ServiceError::TaskTargetChanged)
        );
        let is_external_lock_retry = matches!(
            event,
            WorkerEvent::ExternalEditMerged {
                result: Err(ExternalMergeError::LockBusy { .. }),
                ..
            }
        );
        let failure = match event.write_result() {
            Some(result) => {
                let project_id = written_project.as_deref();
                let mut unanswered = self.unanswered_writes.iter();
                if let Some(at) = unanswered.position(|id| id.as_deref() == project_id) {
                    self.unanswered_writes.remove(at);
                }
                result.err()
            }
            None => None,
        };
        let is_page_save = matches!(
            event,
            WorkerEvent::TaskUpdated {
                detail_generation: Some(_),
                ..
            }
        );
        let changed_task = event.changed_task();
        let page_change_failed = failure.is_some()
            && !target_changed
            && (is_page_save || changed_task.as_ref().is_some_and(|t| self.is_page_of(t)));
        if let Some(task) = changed_task
            && let Some(at) = self
                .unanswered_changes
                .iter()
                .position(|unanswered| *unanswered == task)
        {
            self.unanswered_changes.remove(at);
            if !self.unanswered_changes.contains(&task) {
                self.model.sent_priorities.remove(&task);
            }
        }
        if matches!(
            event,
            WorkerEvent::SourceSaved { .. } | WorkerEvent::SourceSaveCancelled { .. }
        ) {
            self.source_saves.pop_front();
        }
        match event {
            WorkerEvent::SourceWarning { name, message } => {
                if let Some(state) = self.model.source_state_mut(&name)
                    && !state.warnings.contains(&message)
                {
                    state.warnings.push(message);
                }
            }
            WorkerEvent::SourceRefreshed {
                name,
                requested,
                result,
            } => {
                self.handle_source_refreshed(&name, requested, result, window, cx);
                self.sync_quick_create_projects(cx);
            }
            WorkerEvent::SourceSaved { name, result } => {
                if result.is_ok() || result.as_ref().is_err_and(|p| p.may_be_saved) {
                    self.task_sync.try_now(RetryTargets::Source(name.clone()));
                    self.dismiss_remote_undo_dialog(None, window, cx);
                    self.ask_sources_again();
                    self.load_workspace(cx);
                }
                self.settings_controller.source_changed(name, result, cx);
            }
            WorkerEvent::SourceSaveCancelled { .. } => {}
            WorkerEvent::SourceRemoved { name, result } => {
                self.dismiss_remote_undo_dialog(None, window, cx);
                self.load_workspace(cx);
                self.settings_controller.source_changed(name, result, cx);
            }
            WorkerEvent::WorkspaceLoaded {
                generation,
                snapshot,
            } => {
                let pending_external = if !self.startup_pending_edits_shown {
                    self.startup_pending_edits_shown = true;
                    snapshot.pending_external_edits.clone()
                } else {
                    Vec::new()
                };
                self.model.pinned_project = self.project_with_unsaved_text();
                if self.model.apply_workspace_snapshot(generation, snapshot) {
                    self.invalidate_stale_remote_undo_dialog(window, cx);
                    self.refresh_workspace_counts();
                    self.ask_new_sources(cx);
                    self.sync_watcher_roots(cx);
                    self.schedule_grace_timer(window, cx);
                    self.sync_lock_retries(None, window, cx);
                    self.sync_quick_create_projects(cx);
                    if let Some(project_id) = self
                        .detail_editor
                        .as_ref()
                        .map(|e| e.detail.project.id.clone())
                    {
                        self.sync_detail_can_undo_from_snapshot(&project_id);
                    }
                    if self.detail_editor.is_some()
                        && let Route::Detail(r) = &self.model.route
                        && !self
                            .model
                            .project_snapshot(&r.project_id)
                            .is_some_and(|p| p.lock_busy)
                    {
                        self.redraw_active_detail(cx);
                    }
                    if std::mem::take(&mut self.pending_quick_create_on_load) {
                        self.open_quick_create(window, cx);
                    }
                    if !pending_external.is_empty() {
                        let paths: Vec<String> = pending_external
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect();
                        self.show_toast(
                            format!(
                                "Unsaved external edit(s) kept in {} — put the text into the task or delete the file.",
                                paths.join(", ")
                            ),
                            false,
                            cx,
                        );
                    }
                }
            }
            WorkerEvent::ProjectLoaded {
                project_id,
                generation,
                result,
            } => {
                match result {
                    Ok(snapshot) => {
                        self.note_sync_compatibility(&snapshot, cx);
                        let lock_busy = snapshot.lock_busy;
                        let project_error = snapshot
                            .remote
                            .as_ref()
                            .and_then(|remote| {
                                remote
                                    .problem
                                    .as_ref()
                                    .map(|problem| problem.detail.clone())
                                    .or_else(|| (!remote.listed).then(|| "not listed".into()))
                            })
                            .or_else(|| snapshot.error.clone());
                        if self
                            .apply_snapshot_and_refresh_dependents(generation, snapshot, window, cx)
                        {
                            self.sync_detail_can_undo_from_snapshot(&project_id);
                            if let Some(err_detail) = project_error {
                                if self.queue_enabled(&project_id)
                                    && matches!(&self.model.route, Route::Detail(r) if r.project_id == project_id)
                                    && let Some(editor) = self.detail_editor.as_mut()
                                    && editor.detail.project.id == project_id
                                    && let Some(conflict) = editor.conflict.as_mut()
                                {
                                    conflict.latest_detail = None;
                                    editor.pending_keep_mine = None;
                                    editor.conflict_load_gone = false;
                                    editor.conflict_load_error = Some(err_detail);
                                }
                            } else {
                                if !lock_busy
                                    && self.detail_editor.is_some()
                                    && matches!(&self.model.route, Route::Detail(r) if r.project_id == project_id)
                                {
                                    self.redraw_active_detail(cx);
                                }
                                if !self.model.sync_status.problems.is_empty() {
                                    self.task_sync.refresh_comparisons();
                                }
                            }
                        }
                    }
                    Err(err) => {
                        if self.queue_enabled(&project_id)
                            && matches!(&self.model.route, Route::Detail(r) if r.project_id == project_id)
                            && let Some(editor) = self.detail_editor.as_mut()
                            && editor.detail.project.id == project_id
                            && let Some(conflict) = editor.conflict.as_mut()
                        {
                            conflict.latest_detail = None;
                            editor.pending_keep_mine = None;
                            editor.conflict_load_gone = false;
                            editor.conflict_load_error = Some(err.to_string());
                        }
                        if err.is_internal() {
                            let name = self.project_label(&project_id);
                            self.push_persistent_alert(
                                format!("An internal error stopped refreshing {name}."),
                                cx,
                            );
                        } else if err.problem().is_none() {
                            // The state of the source already says so.
                            self.show_toast(err.to_string(), true, cx);
                        }
                        self.schedule_grace_timer(window, cx);
                    }
                }
                self.sync_lock_retries(Some(&project_id), window, cx);
            }
            WorkerEvent::QueuedProjectRead { project_id, result } => match result {
                Ok(snapshot) => {
                    if self.apply_and_refresh_dependents(
                        snapshot,
                        window,
                        cx,
                        AppModel::apply_queued_projection,
                    ) {
                        self.sync_detail_can_undo_from_snapshot(&project_id);
                        if matches!(&self.model.route, Route::Detail(task) if task.project_id == project_id)
                        {
                            self.redraw_active_detail(cx);
                        }
                    }
                }
                Err(error) => self.show_toast(error.to_string(), true, cx),
            },
            WorkerEvent::EligibilityRefreshed { project_id, result } => match result {
                Ok(elig_map) => self.apply_cached_eligibility(&project_id, &elig_map, cx),
                Err(err) => self.show_toast(err.to_string(), true, cx),
            },
            WorkerEvent::DetailLoaded {
                project_id,
                uid,
                generation,
                cached,
                result,
            } => {
                if generation < self.detail_min_gen {
                    cx.notify();
                    return;
                }
                let authoritative = !cached || self.queue_enabled(&project_id);
                if !authoritative {
                    let fetched = self.detail_fresh_at_gen >= generation;
                    if fetched || generation < self.model.detail_gen {
                        cx.notify();
                        return;
                    }
                } else if generation <= self.detail_fetched_gen {
                    cx.notify();
                    return;
                }
                let result = match result {
                    Err(err) if self.is_remote(&project_id) => {
                        let is_open = matches!(&self.model.route, Route::Detail(r) if r.project_id == project_id && r.uid == uid);
                        if is_open && authoritative {
                            self.clear_pending_detail_actions(generation);
                        }
                        self.handle_missing_detail(&project_id, &uid, cached, err, window, cx);
                        return;
                    }
                    result => result,
                };
                match result {
                    Ok(mut detail) => {
                        if crate::task_changes::has_projected_links(
                            &self.model,
                            &detail,
                            &detail.task,
                        ) {
                            (detail.dependencies, detail.hierarchy) =
                                crate::task_changes::detail_links(
                                    &self.model,
                                    &detail,
                                    &detail.task,
                                );
                        }
                        let is_remote = self.is_remote(&detail.project.id);
                        if is_remote {
                            detail.can_undo = self
                                .model
                                .project_snapshot(&detail.project.id)
                                .is_some_and(|p| p.can_undo);
                        }
                        let matches_editor = self.detail_editor.as_ref().is_some_and(|e| {
                            e.matches(&detail.project.id, detail.task.uid.as_str())
                        });
                        if matches_editor
                            && self
                                .detail_editor
                                .as_ref()
                                .is_some_and(|e| !e.same_target(&detail))
                        {
                            if authoritative {
                                let had_force_reload = self
                                    .detail_force_reload
                                    .take_if(|pending| generation >= pending.min_gen)
                                    .is_some();
                                let had_keep_mine = self
                                    .detail_editor
                                    .as_mut()
                                    .and_then(|e| {
                                        e.pending_keep_mine
                                            .take_if(|pending| generation >= pending.min_gen)
                                    })
                                    .is_some();
                                if had_force_reload || had_keep_mine {
                                    self.show_toast(
                                        ServiceError::TaskTargetChanged.to_string(),
                                        true,
                                        cx,
                                    );
                                }
                            }
                            cx.notify();
                            return;
                        }
                        // The cache may be older than the version the conflict is with.
                        if !authoritative
                            && matches_editor
                            && self
                                .detail_editor
                                .as_ref()
                                .is_some_and(|e| e.conflict.is_some())
                        {
                            cx.notify();
                            return;
                        }
                        let apply_gen = if authoritative {
                            generation.max(self.model.detail_gen)
                        } else {
                            generation
                        };
                        let applied = self.model.apply_detail(apply_gen, detail.clone());
                        if !applied {
                            return;
                        }
                        self.detail_load_error = None;
                        if authoritative {
                            self.detail_fetched_gen = self.detail_fetched_gen.max(generation);
                            self.detail_fresh_at_gen =
                                self.detail_fresh_at_gen.max(self.model.detail_gen);
                        }
                        let force_reload = if authoritative {
                            self.detail_force_reload
                                .take_if(|pending| generation >= pending.min_gen)
                        } else {
                            None
                        };
                        if !is_remote {
                            self.sync_snapshot_can_undo(&detail.project.id, detail.can_undo);
                        }
                        let mut run_keep_mine = false;
                        let awaits_change = self.awaits_change_of_page();
                        if matches_editor {
                            if let Some(editor) = self.detail_editor.as_mut() {
                                if let Some(pending) = force_reload {
                                    editor.apply_reload_from_snapshot(
                                        detail,
                                        pending.snapshot.as_ref(),
                                        window,
                                        cx,
                                    );
                                } else if !(awaits_change && editor.is_dirty()) {
                                    // What was read may be a change of this window whose answer
                                    // is still to come, and which that answer then explains.
                                    editor.apply_background_detail(detail, window, cx);
                                }
                                if authoritative
                                    && !awaits_change
                                    && let Some(pending) = editor
                                        .pending_keep_mine
                                        .take_if(|pending| generation >= pending.min_gen)
                                {
                                    let shown_matches =
                                        pending.shown_revision.is_none_or(|shown| {
                                            editor.conflict.as_ref().is_none_or(|conflict| {
                                                conflict
                                                    .latest_detail
                                                    .as_ref()
                                                    .is_some_and(|detail| detail.revision == shown)
                                            })
                                        });
                                    run_keep_mine = shown_matches;
                                }
                            }
                        } else {
                            self.detail_editor = Some(DetailEditorState::new(detail, window, cx));
                        }
                        if run_keep_mine {
                            self.keep_mine_detail_edits(window, cx);
                        }
                    }
                    Err(err) => {
                        if authoritative {
                            self.clear_pending_detail_actions(generation);
                        }
                        if authoritative
                            && let Some(editor) = self.detail_editor.as_mut()
                            && editor.matches(&project_id, &uid)
                            && let Some(conflict) = editor.conflict.as_mut()
                        {
                            conflict.latest_detail = None;
                            editor.pending_keep_mine = None;
                            editor.conflict_load_gone = matches!(err, ServiceError::TaskGone);
                            editor.conflict_load_error = Some(err.to_string());
                        }
                        let message = if err.is_internal() {
                            let label = self.task_label(&project_id, &uid);
                            format!("An internal error stopped loading {label}.")
                        } else {
                            err.to_string()
                        };
                        let is_open = matches!(&self.model.route, Route::Detail(r) if r.project_id == project_id && r.uid == uid);
                        if authoritative && is_open && self.detail_editor.is_none() {
                            self.detail_load_error = Some(DetailLoadError {
                                project_id,
                                uid,
                                message: message.clone(),
                            });
                        }
                        if err.is_internal() {
                            self.push_persistent_alert(message, cx);
                        } else {
                            self.show_toast(message, true, cx);
                        }
                    }
                }
            }
            WorkerEvent::TaskCreated {
                project_id,
                generation,
                result,
            } => {
                let pending_title = self
                    .pending_create_titles
                    .remove(&(project_id.clone(), generation));
                match result {
                    Ok(outcome) => {
                        let created_key = if outcome.created.key.number == 0 {
                            "task".to_string()
                        } else {
                            outcome.created.key.to_string()
                        };
                        if self.apply_mutation_and_refresh_dependents(
                            generation,
                            outcome.snapshot,
                            window,
                            cx,
                        ) {
                            if self.model.route == Route::List
                                && self.model.flat_visible_tasks().iter().any(|r| {
                                    r.project_id == outcome.created.project_id
                                        && r.summary.uid == outcome.created.uid
                                })
                            {
                                self.model.select(outcome.created);
                            }
                            self.scroll_selection_into_view();
                            if matches!(&self.model.route, Route::Detail(r) if r.project_id == project_id)
                            {
                                self.sync_detail_can_undo_from_snapshot(&project_id);
                                self.redraw_active_detail(cx);
                            }
                        }
                        self.show_toast(format!("Created {created_key}"), false, cx);
                        let should_close = self
                            .active_quick_create
                            .as_ref()
                            .is_some_and(|a| a.in_flight == Some((generation, false)));
                        if should_close {
                            let has_failed_drafts = self
                                .active_quick_create
                                .as_ref()
                                .and_then(|a| a.view.upgrade())
                                .is_some_and(|v| v.read(cx).failed_draft_count() > 0);
                            if has_failed_drafts {
                                let focus = self.leaving.is_none();
                                if let Some(active) = self.active_quick_create.as_mut() {
                                    active.in_flight = None;
                                    if let Some(view) = active.view.upgrade() {
                                        view.update(cx, |v, cx| {
                                            v.handle_create_success_keep_open(
                                                &created_key.to_string(),
                                                focus,
                                                window,
                                                cx,
                                            );
                                        });
                                    }
                                }
                            } else if let Some(active) = self.active_quick_create.take()
                                && let Some(view) = active.view.upgrade()
                            {
                                view.update(cx, |v, cx| {
                                    v.handle_create_success_close(window, cx);
                                });
                                self.dialog_was_open = false;
                                self.restore_keyboard_focus(window, cx);
                            }
                        } else if let Some(active) = self.active_quick_create.as_mut()
                            && active.in_flight == Some((generation, true))
                        {
                            active.in_flight = None;
                            if let Some(view) = active.view.upgrade() {
                                view.update(cx, |v, cx| {
                                    v.handle_create_success_more(
                                        &created_key.to_string(),
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }
                    }
                    Err(err) => {
                        let msg = if let Some(may_be_saved) = err.internal_write_may_be_saved() {
                            let alert = self.internal_create_alert(
                                &project_id,
                                pending_title.as_deref(),
                                may_be_saved,
                            );
                            self.push_persistent_alert(alert.clone(), cx);
                            alert
                        } else {
                            let m = err.to_string();
                            self.show_toast(m.clone(), true, cx);
                            m
                        };
                        if let Some(active) = self.active_quick_create.as_mut()
                            && active.in_flight.is_some_and(|(g, _)| g == generation)
                        {
                            active.in_flight = None;
                            let focus = self.leaving.is_none();
                            if let Some(view) = active.view.upgrade() {
                                view.update(cx, |v, cx| {
                                    v.handle_create_error(msg, focus, window, cx)
                                });
                            }
                        }
                    }
                }
            }
            WorkerEvent::TaskUpdated {
                project_id,
                uid,
                detail_generation,
                project_generation,
                result,
            } => {
                let pending_save =
                    detail_generation.and_then(|g| self.pending_detail_saves.remove(&g));
                match result {
                    Ok(mut outcome) => {
                        if !outcome.can_undo_known {
                            let can_undo = self
                                .model
                                .project_snapshot(&project_id)
                                .is_some_and(|p| p.can_undo);
                            outcome.snapshot.can_undo = can_undo;
                            outcome.detail.can_undo = can_undo;
                        }
                        self.show_own_change(project_generation, outcome.snapshot, window, cx);
                        self.sync_snapshot_can_undo(&project_id, outcome.detail.can_undo);
                        if !outcome.detail.can_undo {
                            self.invalidate_stale_remote_undo_dialog(window, cx);
                        }
                        let editor_target_mismatch = self.detail_editor.as_ref().is_some_and(|e| {
                            e.matches(&project_id, &uid) && !e.same_target(&outcome.detail)
                        });
                        if !editor_target_mismatch {
                            let target_detail_gen =
                                detail_generation.unwrap_or(self.model.detail_gen);
                            let applied = self
                                .model
                                .apply_detail(target_detail_gen, outcome.detail.clone());
                            let mut exited_body_edit = false;
                            if let Some(editor) = self.detail_editor.as_mut()
                                && editor.matches(&project_id, &uid)
                                && editor.same_target(&outcome.detail)
                            {
                                if let Some(saved) = pending_save {
                                    let was_body_editing = editor.body_editing();
                                    editor.apply_saved_detail(
                                        outcome.detail.clone(),
                                        &outcome.written,
                                        &saved,
                                        window,
                                        cx,
                                    );
                                    exited_body_edit = was_body_editing && !editor.body_editing();
                                    if !applied
                                        && matches!(&self.model.route, Route::Detail(r) if r.project_id == project_id && r.uid == uid)
                                    {
                                        self.model.active_detail = Some(outcome.detail);
                                    }
                                } else {
                                    editor.apply_external_mutation_detail(
                                        outcome.detail.clone(),
                                        Some(&outcome.pre_revision),
                                        window,
                                        cx,
                                    );
                                    if !applied
                                        && matches!(&self.model.route, Route::Detail(r) if r.project_id == project_id && r.uid == uid)
                                    {
                                        self.model.active_detail = Some(outcome.detail);
                                    }
                                }
                            }
                            if exited_body_edit {
                                self.restore_keyboard_focus(window, cx);
                            }
                        }
                    }
                    Err(ServiceError::RevisionConflict {
                        project_id: conflict_proj,
                        uid: conflict_uid,
                    }) => {
                        let matched_editor = self
                            .detail_editor
                            .as_ref()
                            .is_some_and(|e| e.matches(&conflict_proj, &conflict_uid));
                        if pending_save.is_some() && matched_editor {
                            self.queued_detail_save = None;
                            if let Some(editor) = self.detail_editor.as_mut() {
                                editor.conflict = Some(ExternalConflict {
                                    latest_detail: None,
                                });
                                editor.conflict_load_error = None;
                                editor.conflict_load_gone = false;
                                editor.pending_keep_mine = None;
                            }
                            self.show_toast(
                                "Task was modified externally; reload or keep your edits."
                                    .to_string(),
                                true,
                                cx,
                            );
                        } else {
                            self.show_toast(
                                "Task was modified externally; retry your edit.".to_string(),
                                true,
                                cx,
                            );
                            let capabilities = self.model.project_capabilities(&conflict_proj);
                            if self.is_remote(&conflict_proj)
                                && !capabilities.supports(Capability::Edit)
                            {
                                self.request_refresh_project(&conflict_proj, cx);
                                if matched_editor {
                                    self.refresh_active_detail(false, cx);
                                }
                            }
                        }
                    }
                    Err(err) => {
                        let internal_state = err.internal_write_may_be_saved();
                        let err_msg = if let Some(may_be_saved) = internal_state {
                            self.internal_task_alert(&project_id, &uid, may_be_saved)
                        } else {
                            err.to_string()
                        };
                        if let Some(mut failed) = pending_save {
                            let queued = self.queued_detail_save.take();
                            if let Some(editor) = self.detail_editor.as_mut()
                                && editor.matches(&project_id, &uid)
                            {
                                editor.pending_keep_mine = None;
                                if let Some((_, queued_pending)) = queued {
                                    failed.merge(queued_pending);
                                }
                                editor.rollback_failed_save(&failed, &err_msg, window, cx);
                            }
                        }
                        if internal_state.is_some() {
                            self.push_persistent_alert(err_msg, cx);
                        } else {
                            self.show_toast(err_msg, true, cx);
                        }
                    }
                }
            }
            WorkerEvent::TaskMoved {
                project_id,
                uid,
                generation,
                result,
            } => match result {
                Ok(outcome) => {
                    let moved = outcome
                        .snapshot
                        .tasks
                        .iter()
                        .find(|row| row.summary.uid == uid)
                        .map(|row| {
                            let label = if row.summary.key.number == 0 {
                                "Task".to_string()
                            } else {
                                row.summary.key.to_string()
                            };
                            format!("{label} {}", row.summary.state)
                        });
                    self.show_own_change(generation, outcome.snapshot, window, cx);
                    self.sync_detail_can_undo_from_snapshot(&project_id);
                    if let Some(detail) = outcome.detail
                        && let Some(editor) = self.detail_editor.as_mut()
                        && editor.matches(&project_id, &uid)
                        && editor.same_target(&detail)
                    {
                        editor.apply_external_mutation_detail(
                            detail.clone(),
                            Some(&outcome.pre_revision),
                            window,
                            cx,
                        );
                        if matches!(&self.model.route, Route::Detail(r) if r.project_id == project_id && r.uid == uid)
                        {
                            self.model.active_detail = Some(detail);
                        }
                    }
                    let unblocked = (!outcome.unblocked.is_empty()).then(|| {
                        let keys: Vec<_> =
                            outcome.unblocked.iter().map(ToString::to_string).collect();
                        format!("Unblocked {}", keys.join(", "))
                    });
                    let said: Vec<_> = moved.into_iter().chain(unblocked).collect();
                    if !said.is_empty() {
                        self.show_toast(said.join(". "), false, cx);
                    }
                }
                Err(ServiceError::ConfirmClose(question)) => {
                    self.close_leave_dialog(window, cx);
                    self.leaving = None;
                    self.request_refresh_project(&project_id, cx);
                    self.snapshot_page_focus(window, cx);
                    crate::views::subtasks::confirm_close(
                        TriageContext {
                            registry: self.shortcuts.registry.clone(),
                            palette: self.palette,
                        },
                        *question,
                        cx.weak_entity(),
                        window,
                        cx,
                    );
                }
                Err(ServiceError::ChooseTerminal(question)) => {
                    self.close_leave_dialog(window, cx);
                    self.leaving = None;
                    if !self.queue_enabled(&project_id) {
                        self.request_refresh_project(&project_id, cx);
                    }
                    self.snapshot_page_focus(window, cx);
                    let task = question.task.clone();
                    let weak = cx.weak_entity();
                    open_terminal_state_picker(
                        TriageContext {
                            registry: self.shortcuts.registry.clone(),
                            palette: self.palette,
                        },
                        *question,
                        move |target, _, app| {
                            let _ = weak.update(app, |this, cx| {
                                this.move_to_state(task.clone(), target, false, true, cx);
                            });
                        },
                        window,
                        cx,
                    );
                }
                Err(err) => {
                    if let Some(may_be_saved) = err.internal_write_may_be_saved() {
                        let alert = self.internal_task_alert(&project_id, &uid, may_be_saved);
                        self.push_persistent_alert(alert, cx);
                    } else {
                        self.show_toast(err.to_string(), true, cx);
                    }
                }
            },
            WorkerEvent::TaskDeleted {
                project_id,
                uid,
                generation,
                result,
            } => match result {
                Ok(snapshot) => {
                    if let Some((_, dialog_view)) = self
                        .active_delete_dialog
                        .take_if(|(gen_id, _)| *gen_id == generation)
                    {
                        let _ = dialog_view.update(cx, |view, cx| {
                            view.close_dialog(window, cx);
                        });
                        if !window.has_active_dialog(cx) {
                            self.dialog_was_open = false;
                            self.restore_keyboard_focus(window, cx);
                        }
                    }
                    self.show_own_change(generation, snapshot, window, cx);
                    self.sync_detail_can_undo_from_snapshot(&project_id);
                    if matches!(
                        &self.model.route,
                        Route::Detail(r) if r.project_id == project_id && r.uid == uid
                    ) {
                        self.pop_detail_internal(window, cx);
                        self.scroll_selection_into_view();
                        if !window.has_active_dialog(cx) {
                            self.focus_handle.focus(window, cx);
                            self.remember_root_focus();
                        }
                    }
                }
                Err(err) => {
                    let internal_state = err.internal_write_may_be_saved();
                    let msg = if let Some(may_be_saved) = internal_state {
                        self.internal_task_alert(&project_id, &uid, may_be_saved)
                    } else {
                        err.to_string()
                    };
                    if internal_state.is_some() {
                        self.push_persistent_alert(msg.clone(), cx);
                    }
                    let shown_in_dialog = self
                        .active_delete_dialog
                        .as_ref()
                        .filter(|(gen_id, _)| *gen_id == generation)
                        .is_some_and(|(_, dialog_view)| {
                            dialog_view
                                .update(cx, |view, cx| {
                                    if view.is_closed() {
                                        false
                                    } else {
                                        view.set_error(msg.clone(), cx);
                                        true
                                    }
                                })
                                .unwrap_or(false)
                        });
                    if !shown_in_dialog {
                        self.active_delete_dialog
                            .take_if(|(gen_id, _)| *gen_id == generation);
                        if internal_state.is_none() {
                            self.show_toast(msg, true, cx);
                        }
                    }
                }
            },
            WorkerEvent::DependencyChanged {
                project_id,
                uid,
                detail_generation,
                project_generation,
                result,
            } => match result {
                Ok(mut outcome) => {
                    if !outcome.can_undo_known {
                        let can_undo = self
                            .model
                            .project_snapshot(&project_id)
                            .is_some_and(|p| p.can_undo);
                        outcome.snapshot.can_undo = can_undo;
                        outcome.detail.can_undo = can_undo;
                    }
                    self.show_own_change(project_generation, outcome.snapshot, window, cx);
                    self.sync_snapshot_can_undo(&project_id, outcome.detail.can_undo);
                    if !outcome.detail.can_undo {
                        self.invalidate_stale_remote_undo_dialog(window, cx);
                    }
                    let editor_target_mismatch = self.detail_editor.as_ref().is_some_and(|e| {
                        e.matches(&project_id, &uid) && !e.same_target(&outcome.detail)
                    });
                    if !editor_target_mismatch {
                        let applied = self
                            .model
                            .apply_detail(detail_generation, outcome.detail.clone());
                        if let Some(editor) = self.detail_editor.as_mut()
                            && editor.matches(&project_id, &uid)
                            && editor.same_target(&outcome.detail)
                        {
                            editor.apply_external_mutation_detail(
                                outcome.detail.clone(),
                                Some(&outcome.pre_revision),
                                window,
                                cx,
                            );
                            if !applied
                                && matches!(&self.model.route, Route::Detail(r) if r.project_id == project_id && r.uid == uid)
                            {
                                self.model.active_detail = Some(outcome.detail);
                            }
                        } else if self.detail_editor.as_ref().is_some_and(|editor| {
                            editor
                                .detail
                                .hierarchy
                                .sub_tasks
                                .iter()
                                .any(|child| child.uid == uid)
                        }) {
                            self.redraw_active_detail(cx);
                        }
                    }
                }
                Err(err) => {
                    if !is_internal_write_error
                        && self.is_remote(&project_id)
                        && self.detail_editor.as_ref().is_some_and(|editor| {
                            editor
                                .detail
                                .hierarchy
                                .sub_tasks
                                .iter()
                                .any(|child| child.uid == uid)
                        })
                    {
                        self.request_refresh_project(&project_id, cx);
                    }
                    if let Some(may_be_saved) = err.internal_write_may_be_saved() {
                        let alert = self.internal_task_alert(&project_id, &uid, may_be_saved);
                        self.push_persistent_alert(alert, cx);
                    } else {
                        self.show_toast(err.to_string(), true, cx);
                    }
                }
            },
            WorkerEvent::ProjectUndone {
                project_id,
                generation,
                result,
            } => match result {
                Ok(UndoAnswer::Done(outcome)) => {
                    self.show_undone(&project_id, generation, *outcome, window, cx);
                }
                Ok(UndoAnswer::Ask(question)) => {
                    self.ask_about_undo(project_id, *question, window, cx);
                }
                Err(err) => {
                    if self.is_remote(&project_id)
                        && err.problem().is_none_or(|p| {
                            !p.concerns_source()
                                && !matches!(
                                    p.kind,
                                    crate::remote::ProblemKind::AccessLost
                                        | crate::remote::ProblemKind::ProjectDeleted
                                        | crate::remote::ProblemKind::Unsupported
                                )
                        })
                    {
                        self.request_refresh_project(&project_id, cx);
                    }
                    if let Some(may_be_saved) = err.internal_write_may_be_saved() {
                        let alert = self.internal_project_alert(&project_id, may_be_saved);
                        self.push_persistent_alert(alert, cx);
                    } else {
                        self.show_toast(err.to_string(), true, cx);
                    }
                }
            },
            WorkerEvent::PendingAdopted {
                project_id,
                generation,
                result,
            } => match result {
                Ok(outcome) => {
                    if self.apply_snapshot_and_refresh_dependents(
                        generation,
                        outcome.snapshot,
                        window,
                        cx,
                    ) {
                        self.sync_detail_can_undo_from_snapshot(&project_id);
                    }
                    self.show_toast(outcome.message, false, cx);
                }
                Err(err) => {
                    if let Some(may_be_saved) = err.internal_write_may_be_saved() {
                        let alert = self.internal_project_alert(&project_id, may_be_saved);
                        self.push_persistent_alert(alert, cx);
                    } else {
                        self.show_toast(err.to_string(), true, cx);
                    }
                }
            },
            WorkerEvent::ExternalEditPrepared {
                project_id,
                uid,
                result,
            } => match result {
                Ok(PreparedExternalEdit::Unsupported) => self.show_toast(
                    "External editor is only available for Markdown tasks.",
                    false,
                    cx,
                ),
                Ok(PreparedExternalEdit::Reuse { draft, gone_drafts }) => {
                    self.unwatch_gone_drafts(&gone_drafts);
                    self.launch_external_editor(draft.path().to_path_buf(), cx);
                }
                Ok(PreparedExternalEdit::Ready {
                    key,
                    original,
                    draft,
                    others,
                    gone_drafts,
                }) => {
                    self.unwatch_gone_drafts(&gone_drafts);
                    let path = draft.path().to_path_buf();
                    let dir = draft.dir().to_path_buf();
                    let base = original.text.as_bytes().to_vec();
                    {
                        let mut store = self.external_edits.borrow_mut();
                        store.draft_watcher.watch(
                            path.clone(),
                            project_id.clone(),
                            uid.clone(),
                            dir,
                            base,
                        );
                        store.edits.insert(
                            path.clone(),
                            ActiveExternalEdit {
                                project_id,
                                uid,
                                original,
                                use_memory_base: false,
                                draft,
                                lock_retries: 0,
                                lock_retry_started_at: None,
                                lock_retry_notified: false,
                                last_retry_text: None,
                            },
                        );
                    }
                    if !others.is_empty() {
                        let paths: Vec<String> =
                            others.iter().map(|p| p.display().to_string()).collect();
                        self.show_toast(
                            format!(
                                "Another edit of {key} is still open or was not saved; its text is in {}",
                                paths.join(", ")
                            ),
                            false,
                            cx,
                        );
                    }
                    self.launch_external_editor(path, cx);
                }
                Err(err) if err.is_internal() => {
                    let label = self.task_label(&project_id, &uid);
                    self.push_persistent_alert(
                        format!("An internal error stopped opening {label} in an external editor."),
                        cx,
                    );
                }
                Err(err) => self.show_toast(err.to_string(), true, cx),
            },
            WorkerEvent::ExternalEditMerged {
                draft_path,
                project_id,
                uid,
                generation,
                result,
            } => {
                self.external_edits
                    .borrow_mut()
                    .window_merging
                    .remove(&draft_path);
                match result {
                    Ok(outcome) => {
                        self.sync_snapshot_can_undo(&project_id, outcome.can_undo);
                        if let Some(snapshot) = outcome.snapshot {
                            self.show_own_change(generation, snapshot, window, cx);
                        }
                        if let Some(detail) = outcome.detail
                            && let Some(editor) = self.detail_editor.as_mut()
                            && editor.matches(&project_id, &uid)
                            && editor.same_target(&detail)
                        {
                            editor.apply_external_mutation_detail(
                                detail.clone(),
                                outcome.pre_revision.as_ref(),
                                window,
                                cx,
                            );
                            if matches!(&self.model.route, Route::Detail(r) if r.project_id == project_id && r.uid == uid)
                            {
                                self.model.active_detail = Some(detail);
                            }
                        }
                        {
                            let mut store = self.external_edits.borrow_mut();
                            if let Some(edit) = store.edits.get_mut(&draft_path) {
                                edit.original.text = outcome.new_base.clone();
                                edit.use_memory_base = outcome.base_update_failed;
                                edit.reset_lock_retry();
                            }
                            store.draft_watcher.finish_merge(
                                &draft_path,
                                MergeOutcome::Merged(outcome.new_base.into_bytes()),
                            );
                        }
                        if !outcome.warnings.is_empty() {
                            self.show_toast(outcome.warnings.join(" "), true, cx);
                        }
                    }
                    Err(ExternalMergeError::LockBusy { path }) => {
                        let (delay, notify) = {
                            let mut store = self.external_edits.borrow_mut();
                            store
                                .draft_watcher
                                .finish_merge(&draft_path, MergeOutcome::RetryPending);
                            let notify_after = store.lock_busy_notify_after;
                            store
                                .edits
                                .get_mut(&draft_path)
                                .map_or((Duration::from_secs(5), false), |edit| {
                                    edit.next_lock_delay(notify_after)
                                })
                        };
                        self.external_edits
                            .borrow()
                            .draft_watcher
                            .schedule_retry(&draft_path, delay);
                        if notify {
                            self.show_toast(
                                format!(
                                    "Project is locked; your edit is kept in {}.",
                                    path.display()
                                ),
                                true,
                                cx,
                            );
                        }
                    }
                    Err(ExternalMergeError::Internal {
                        path, may_be_saved, ..
                    }) => {
                        self.external_edits
                            .borrow()
                            .draft_watcher
                            .finish_merge(&draft_path, MergeOutcome::Failed);
                        let alert = self.internal_external_edit_alert(
                            &project_id,
                            &uid,
                            &path,
                            may_be_saved,
                        );
                        self.push_persistent_alert(alert, cx);
                    }
                    Err(err) => {
                        self.external_edits
                            .borrow()
                            .draft_watcher
                            .finish_merge(&draft_path, MergeOutcome::Failed);
                        self.show_toast(err.to_string(), true, cx);
                    }
                }
            }
        }
        // Ordered by user-issue sequence in OwnWrites so overtaken answers, failed-after-write
        // changes, and foreign-change undos all stay exact.
        self.model.last_mutated_project = self
            .worker
            .last_changed_project()
            .filter(|id| self.model.project_snapshot(id).is_some());
        if self.model.route == Route::List && self.route_context != CTX_LIST {
            self.page_closed(window, cx);
            self.scroll_selection_into_view();
            if !window.has_active_dialog(cx) {
                self.focus_handle.focus(window, cx);
                self.remember_root_focus();
            }
        } else if !window.has_active_dialog(cx) && window.focused(cx).is_none() {
            self.focus_handle.focus(window, cx);
            self.remember_root_focus();
        }
        self.forget_settled_departure();
        let is_same = match (self.model.selected_task(), &selected) {
            (Some(now), Some(before)) => now.is_same_task(before),
            (now, before) => now.is_none() && before.is_none(),
        };
        if !is_same && self.model.unconfirmed_since().is_none() {
            self.scroll_selection_into_view();
        }
        let not_sent = self.continue_detail_save(window, cx);
        if page_change_failed {
            // What was read before this answer was left out, and only a success explains it.
            self.refresh_active_detail(false, cx);
        }
        if failure.is_some()
            && !target_changed
            && !is_external_lock_retry
            && let Some(project_id) = written_project.as_deref()
            && self.model.project_snapshot(project_id).is_some_and(|p| {
                p.project.backend != BackendKind::Remote || is_internal_write_error
            })
        {
            self.request_refresh_project(project_id, cx);
        }
        if let Some(leaving) = self.leaving.as_mut() {
            leaving.failure = leaving.failure.take().or(failure).or(not_sent);
            self.continue_leaving(window, cx);
        }
        cx.notify();
    }

    fn project_task_states(&self, project_id: &str) -> std::collections::BTreeMap<String, String> {
        self.model
            .project_snapshot(project_id)
            .map(|snap| {
                snap.tasks
                    .iter()
                    .map(|t| (t.summary.uid.clone(), t.summary.state.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn refresh_dependents_if_changed(
        &mut self,
        project_id: &str,
        prev_states: &std::collections::BTreeMap<String, String>,
        cx: &mut Context<Self>,
    ) -> HashSet<String> {
        let Some(changed_snap) = self.model.project_snapshot(project_id) else {
            return HashSet::new();
        };
        let curr_states: std::collections::BTreeMap<String, String> = changed_snap
            .tasks
            .iter()
            .map(|t| (t.summary.uid.clone(), t.summary.state.clone()))
            .collect();
        if &curr_states == prev_states {
            return HashSet::new();
        }
        let changed_source = changed_snap.project.source.clone();
        let changed_is_remote = changed_snap.project.backend == cadet_registry::BackendKind::Remote;
        let remote_authority = if let Some(src) = &changed_source {
            Some(cadet_core::DependencyAuthority::Source(src.clone()))
        } else if changed_is_remote {
            Some(cadet_core::DependencyAuthority::RemoteProject(
                project_id.to_string(),
            ))
        } else {
            None
        };
        let mut uids: HashSet<String> = prev_states.keys().cloned().collect();
        uids.extend(curr_states.keys().cloned());
        let dependents: Vec<(String, Option<String>)> = self
            .model
            .snapshot
            .projects
            .iter()
            .filter(|snap| snap.project.id != project_id)
            .filter(|snap| {
                if snap.project.source == changed_source
                    && (!changed_is_remote || changed_source.is_some())
                {
                    snap.tasks.iter().any(|row| {
                        row.summary.depends_on.iter().any(|raw| {
                            cadet_core::TaskUid::parse(raw)
                                .is_some_and(|u| uids.contains(u.as_str()))
                        })
                    })
                } else if snap.project.backend != cadet_registry::BackendKind::Remote
                    && let Some(authority) = &remote_authority
                {
                    snap.tasks.iter().any(|row| {
                        row.summary.depends_on.iter().any(|raw| {
                            cadet_core::DependencyLink::parse(raw).is_some_and(|link| {
                                &link.authority == authority && uids.contains(link.uid.as_str())
                            })
                        })
                    })
                } else {
                    false
                }
            })
            .map(|snap| (snap.project.id.clone(), snap.project.source.clone()))
            .collect();
        let today = self.today();
        let mut active_local_affected = false;
        let mut refreshed_locals = HashSet::new();
        for (dep_id, dep_source) in dependents {
            let cmd = if dep_source.is_some() {
                WorkerCommand::RefreshCachedEligibility { project_id: dep_id }
            } else {
                if matches!(&self.model.route, Route::Detail(r) if r.project_id == dep_id) {
                    active_local_affected = true;
                }
                refreshed_locals.insert(dep_id.clone());
                let generation = self.model.next_project_gen(&dep_id);
                WorkerCommand::RefreshProject {
                    project_id: dep_id,
                    generation,
                    today,
                }
            };
            self.send_worker(cmd);
        }
        if active_local_affected {
            self.refresh_active_detail(false, cx);
        }
        cx.notify();
        refreshed_locals
    }

    fn apply_cached_eligibility(
        &mut self,
        project_id: &str,
        elig_map: &std::collections::BTreeMap<String, crate::service::CachedTaskEligibility>,
        cx: &mut Context<Self>,
    ) {
        let Some(snap) = self
            .model
            .snapshot
            .projects
            .iter_mut()
            .find(|p| p.project.id == project_id)
        else {
            return;
        };
        let mut any_updated = false;
        for row in &mut snap.tasks {
            if let Some(entry) = elig_map.get(&row.summary.uid) {
                row.progress = entry.progress.clone();
                any_updated = true;
                if snap.remote.is_none() || entry.depends_on != row.summary.depends_on {
                    continue;
                }
                row.waits = entry.eligibility.waits.clone();
                row.is_eligible = entry.eligibility.is_eligible;
                row.eligibility_unknown = entry.eligibility.eligibility_unknown;
            }
        }
        if any_updated
            && self.detail_editor.is_some()
            && matches!(&self.model.route, Route::Detail(r) if r.project_id == project_id)
        {
            self.redraw_active_detail(cx);
        }
        if any_updated {
            self.model.pending_changes.refresh(
                &self.model.snapshot.projects,
                &self.model.sources,
                Some(project_id),
            );
        }
        cx.notify();
    }

    fn refresh_workspace_counts(&mut self) {
        let local: Vec<_> = self
            .model
            .snapshot
            .projects
            .iter()
            .filter(|p| p.project.source.is_none())
            .collect();
        let parents: HashSet<_> = local
            .iter()
            .flat_map(|p| &p.tasks)
            .filter_map(|row| row.summary.parent.as_ref().map(|uid| uid.as_str()))
            .collect();
        let refresh: Vec<_> = local
            .iter()
            .filter(|p| {
                p.tasks
                    .iter()
                    .any(|row| row.progress.is_some() || parents.contains(row.summary.uid.as_str()))
            })
            .map(|p| p.project.id.clone())
            .collect();
        for project_id in refresh {
            self.send_worker(WorkerCommand::RefreshCachedEligibility { project_id });
        }
    }

    fn hierarchy_peers(&self, next: &ProjectSnapshot) -> HashSet<String> {
        let mut affected = HashSet::new();
        let Some(previous) = self
            .model
            .snapshot
            .projects
            .iter()
            .find(|p| p.project.id == next.project.id)
        else {
            return affected;
        };
        let peers: Vec<_> = self
            .model
            .snapshot
            .projects
            .iter()
            .filter(|p| p.project.source == next.project.source && p.project.id != next.project.id)
            .collect();
        if peers.is_empty() || next.lock_busy {
            return affected;
        }
        let availability_changed = previous.error.is_some() != next.error.is_some();
        let mut changes: HashMap<_, _> = previous
            .tasks
            .iter()
            .map(|r| (r.summary.uid.as_str(), r))
            .collect();
        let mut parents = Vec::new();
        for row in &next.tasks {
            let old = changes.remove(row.summary.uid.as_str());
            if old.is_some_and(|r| {
                r.summary.parent == row.summary.parent
                    && r.is_terminal == row.is_terminal
                    && r.summary.state == row.summary.state
                    && r.summary.key == row.summary.key
                    && r.summary.title == row.summary.title
            }) {
                continue;
            }
            parents.extend(old.and_then(|r| r.summary.parent.as_ref()));
            parents.extend(row.summary.parent.as_ref());
        }
        parents.extend(changes.values().filter_map(|r| r.summary.parent.as_ref()));
        if availability_changed {
            affected.extend(
                peers
                    .iter()
                    .filter(|p| p.tasks.iter().any(|r| r.progress.is_some()))
                    .map(|p| p.project.id.clone()),
            );
        }
        if let Route::Detail(open) = &self.model.route
            && let Some(peer) = peers.iter().find(|p| p.project.id == open.project_id)
            && let Some(parent) = peer
                .tasks
                .iter()
                .find(|r| r.summary.uid == open.uid)
                .and_then(|r| r.summary.parent.as_ref())
            && previous
                .tasks
                .iter()
                .chain(&next.tasks)
                .any(|r| r.summary.uid == parent.as_str())
        {
            affected.insert(open.project_id.clone());
        }
        if !parents.is_empty() {
            let rows: HashMap<_, _> = peers
                .iter()
                .flat_map(|p| &p.tasks)
                .chain(&next.tasks)
                .map(|r| (r.summary.uid.as_str(), r))
                .collect();
            let mut seen = HashSet::new();
            while let Some(uid) = parents.pop() {
                if seen.insert(uid)
                    && let Some(row) = rows.get(uid.as_str())
                {
                    if row.project_id != next.project.id {
                        affected.insert(row.project_id.clone());
                    }
                    parents.extend(row.summary.parent.as_ref());
                }
            }
        }
        affected
    }

    fn apply_snapshot_and_refresh_dependents(
        &mut self,
        generation: u64,
        snapshot: ProjectSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.apply_and_refresh_dependents(snapshot, window, cx, |model, snapshot| {
            model.apply_project_snapshot(generation, snapshot)
        })
    }

    fn apply_mutation_and_refresh_dependents(
        &mut self,
        generation: u64,
        snapshot: ProjectSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.apply_and_refresh_dependents(snapshot, window, cx, |model, snapshot| {
            model.apply_written_snapshot(generation, snapshot)
        })
    }

    fn apply_and_refresh_dependents(
        &mut self,
        snapshot: ProjectSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
        apply: impl FnOnce(&mut AppModel, ProjectSnapshot) -> bool,
    ) -> bool {
        let project_id = snapshot.project.id.clone();
        let prev_states = self.project_task_states(&project_id);
        let prev_snap = self.model.project_snapshot(&project_id);
        let prev_error = prev_snap.and_then(|p| p.error.clone());
        let prev_remote = prev_snap.and_then(|p| p.remote.as_ref());
        let prev_problem = prev_remote.and_then(|r| r.problem.clone());
        let prev_synced_ms = prev_remote.and_then(|r| r.synced_ms);
        let prev_queue = prev_remote.map(|r| r.queue.clone());
        let next_error = snapshot.error.clone();
        let next_problem = snapshot.remote.as_ref().and_then(|r| r.problem.clone());
        let next_synced_ms = snapshot.remote.as_ref().and_then(|r| r.synced_ms);
        let next_queue = snapshot.remote.as_ref().map(|r| r.queue.clone());
        let remote_authority = if let Some(src) = &snapshot.project.source {
            Some(cadet_core::DependencyAuthority::Source(src.clone()))
        } else if snapshot.project.backend == cadet_registry::BackendKind::Remote {
            Some(cadet_core::DependencyAuthority::RemoteProject(
                project_id.clone(),
            ))
        } else {
            None
        };
        let peers = self.hierarchy_peers(&snapshot);
        if !apply(&mut self.model, snapshot) {
            return false;
        }
        self.invalidate_stale_remote_undo_dialog(window, cx);
        self.sync_watcher_project(&project_id);
        self.schedule_grace_timer(window, cx);
        self.sync_lock_retries(Some(&project_id), window, cx);
        self.sync_quick_create_projects(cx);
        let refreshed_locals = self.refresh_dependents_if_changed(&project_id, &prev_states, cx);
        if (prev_problem.is_some() != next_problem.is_some()
            || prev_error.is_some() != next_error.is_some()
            || prev_synced_ms != next_synced_ms
            || prev_queue != next_queue)
            && let Some(authority) = remote_authority
        {
            self.refresh_local_dependents_of_authority(&authority, &refreshed_locals, cx);
        }
        for project_id in peers {
            self.send_worker(WorkerCommand::RefreshCachedEligibility { project_id });
        }
        true
    }

    fn show_own_change(
        &mut self,
        generation: u64,
        snapshot: ProjectSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_mutation_and_refresh_dependents(generation, snapshot, window, cx);
    }

    fn ask_new_sources(&mut self, cx: &mut Context<Self>) {
        self.refresh_sources(Duration::MAX, cx);
    }

    fn clear_pending_detail_actions(&mut self, generation: u64) {
        if generation >= self.detail_fetch_requested_gen {
            self.detail_force_reload
                .take_if(|pending| generation >= pending.min_gen);
            if let Some(editor) = self.detail_editor.as_mut() {
                editor
                    .pending_keep_mine
                    .take_if(|pending| generation >= pending.min_gen);
            }
        }
    }

    // Problems of the source are shown by its state, so only what it does not say goes here.
    fn handle_missing_detail(
        &mut self,
        project_id: &str,
        uid: &str,
        cached: bool,
        err: ServiceError,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_open = matches!(&self.model.route, Route::Detail(r) if r.project_id == project_id && r.uid == uid);
        if !is_open {
            return;
        }
        let shown = self
            .detail_editor
            .as_ref()
            .is_some_and(|editor| editor.matches(project_id, uid));
        let authoritative = !cached || self.queue_enabled(project_id);
        let offline = self.model.remote_problem(project_id).is_some();
        if authoritative
            && shown
            && !matches!(err, ServiceError::TaskGone)
            && let Some(editor) = self.detail_editor.as_mut()
            && let Some(conflict) = editor.conflict.as_mut()
        {
            conflict.latest_detail = None;
            editor.pending_keep_mine = None;
            editor.conflict_load_gone = false;
            editor.conflict_load_error = Some(err.to_string());
        }
        match err {
            ServiceError::TaskGone
                if cached && self.model.pending_changes.contains(project_id, uid) => {}
            ServiceError::TaskGone if !authoritative && (!offline || shown) => {}
            ServiceError::TaskGone if shown && self.detail_has_unsaved_edits() => {
                if let Some(editor) = self.detail_editor.as_mut()
                    && let Some(conflict) = editor.conflict.as_mut()
                {
                    conflict.latest_detail = None;
                    editor.pending_keep_mine = None;
                    editor.conflict_load_gone = true;
                    editor.conflict_load_error =
                        Some("This task is no longer available on the server.".into());
                }
                self.show_toast(
                    "This task is no longer available on the server. Copy any text you want to keep.",
                    true,
                    cx,
                );
            }
            ServiceError::TaskGone => {
                self.show_toast("This task is no longer on its server.", true, cx);
                self.model.pop_gone_detail();
                self.page_closed(window, cx);
                self.scroll_selection_into_view();
                self.focus_handle.focus(window, cx);
            }
            err if err.is_internal() => {
                let label = self.task_label(project_id, uid);
                self.push_persistent_alert(
                    format!("An internal error stopped loading {label}."),
                    cx,
                );
            }
            err if shown && err.problem().is_some() => {}
            err => self.show_toast(err.to_string(), true, cx),
        }
        cx.notify();
    }

    fn send_worker(&mut self, cmd: WorkerCommand) -> WorkerEnqueue {
        let written = cmd.is_write().then(|| cmd.project_id().map(String::from));
        let changed_task = cmd.changed_task();
        let status = self.worker.send_command(cmd);
        if status == WorkerEnqueue::Enqueued {
            self.active_requests += 1;
            if let Some(Some(project_id)) = &written {
                self.bump_db_stamp_epoch(project_id);
                self.bump_md_stamp_epoch(project_id);
            }
            self.unanswered_writes.extend(written);
            self.unanswered_changes.extend(changed_task);
        }
        status
    }

    fn bump_db_stamp_epoch(&mut self, project_id: &str) {
        let next = self.next_db_stamp_epoch;
        self.next_db_stamp_epoch = self.next_db_stamp_epoch.saturating_add(1);
        self.db_stamp_epochs.insert(project_id.to_string(), next);
    }

    fn local_db_check_targets(&self) -> Vec<(String, u64, PathBuf, PathBuf)> {
        self.model
            .snapshot
            .projects
            .iter()
            .filter(|p| p.project.backend == BackendKind::LocalDb && !p.lock_busy)
            .filter(|p| {
                !self
                    .unanswered_writes
                    .iter()
                    .any(|w| w.as_deref() == Some(p.project.id.as_str()))
            })
            .filter_map(|p| {
                let epoch = self
                    .db_stamp_epochs
                    .get(&p.project.id)
                    .copied()
                    .unwrap_or(0);
                p.project
                    .place()
                    .map(|place| (p.project.id.clone(), epoch, place.store, place.config))
            })
            .collect()
    }

    fn apply_db_stamp_check(
        &mut self,
        current: Vec<(String, u64, DbStamp)>,
        cx: &mut Context<Self>,
    ) {
        for (project_id, epoch, stamp) in current {
            let Some(proj) = self.model.project_snapshot(&project_id) else {
                continue;
            };
            if proj.lock_busy {
                continue;
            }
            if self.db_stamp_epochs.get(&project_id).copied().unwrap_or(0) != epoch {
                continue;
            }
            if self
                .unanswered_writes
                .iter()
                .any(|w| w.as_deref() == Some(project_id.as_str()))
            {
                continue;
            }
            let prev = self.db_stamps.get(&project_id);
            if prev != Some(&stamp) {
                self.db_stamps.insert(project_id.clone(), stamp);
                self.request_refresh_project(&project_id, cx);
            }
        }
    }

    fn sync_db_check_task(&mut self, cx: &mut Context<Self>) {
        let local_db_ids: HashSet<String> = self
            .model
            .snapshot
            .projects
            .iter()
            .filter(|p| p.project.backend == BackendKind::LocalDb)
            .map(|p| p.project.id.clone())
            .collect();
        self.db_stamps.retain(|id, _| local_db_ids.contains(id));
        self.db_stamp_epochs
            .retain(|id, _| local_db_ids.contains(id));
        let updates: Vec<(String, DbStamp)> = self
            .model
            .snapshot
            .projects
            .iter()
            .filter(|p| p.project.backend == BackendKind::LocalDb)
            .filter_map(|p| p.db_stamp.clone().map(|s| (p.project.id.clone(), s)))
            .collect();
        for (id, stamp) in updates {
            self.db_stamps.insert(id.clone(), stamp);
            self.bump_db_stamp_epoch(&id);
        }
        if !self.config.enable_watcher || local_db_ids.is_empty() {
            self.db_check_task = None;
            return;
        }
        if self.db_check_task.is_some() {
            return;
        }
        let interval = self
            .config
            .watcher_poll_interval
            .unwrap_or(DB_CHECK_INTERVAL);
        self.db_check_task = Some(cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor().timer(interval).await;
                let targets = match weak.read_with(cx, |this, _| this.local_db_check_targets()) {
                    Ok(targets) => targets,
                    Err(_) => break,
                };
                if targets.is_empty() {
                    continue;
                }
                let current: Vec<(String, u64, DbStamp)> = cx
                    .background_executor()
                    .spawn(async move {
                        targets
                            .into_iter()
                            .map(|(id, epoch, store, config)| {
                                (id, epoch, DbStamp::read(&store, &config))
                            })
                            .collect()
                    })
                    .await;
                if weak
                    .update(cx, |this, cx| this.apply_db_stamp_check(current, cx))
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    fn sync_watcher_roots(&mut self, cx: &mut Context<Self>) {
        if let Some(watcher) = self.watcher.as_mut() {
            let roots = self
                .model
                .snapshot
                .projects
                .iter()
                .filter_map(|p| {
                    (p.project.backend == BackendKind::Markdown)
                        .then(|| {
                            p.project
                                .path
                                .clone()
                                .map(|path| (p.project.id.clone(), path))
                        })
                        .flatten()
                })
                .collect();
            watcher.sync_roots(roots);
            for proj in &self.model.snapshot.projects {
                if proj.project.backend == BackendKind::Markdown {
                    watcher.set_known_paths(&proj.project.id, proj.known_paths.clone());
                }
            }
        }
        self.sync_db_check_task(cx);
        self.sync_md_check_task(cx);
    }

    fn bump_md_stamp_epoch(&mut self, project_id: &str) {
        let next = self.next_md_stamp_epoch;
        self.next_md_stamp_epoch = self.next_md_stamp_epoch.saturating_add(1);
        self.md_stamp_epochs.insert(project_id.to_string(), next);
    }

    fn markdown_check_targets(&self) -> Vec<MarkdownCheckTarget> {
        self.model
            .snapshot
            .projects
            .iter()
            .filter(|p| p.project.backend == BackendKind::Markdown && !p.lock_busy)
            .filter(|p| !self.model.pending_changes.has_project(&p.project.id))
            .filter(|p| {
                !self
                    .unanswered_writes
                    .iter()
                    .any(|w| w.as_deref() == Some(p.project.id.as_str()))
            })
            .filter_map(|p| {
                let root = p.project.path.clone()?;
                let epoch = self
                    .md_stamp_epochs
                    .get(&p.project.id)
                    .copied()
                    .unwrap_or(0);
                let prev_stamp = self.md_stamps.get(&p.project.id).cloned();
                let known_rel_paths = self
                    .md_known_rel_paths
                    .get(&p.project.id)
                    .cloned()
                    .unwrap_or_default();
                let dirty_on_any_change =
                    p.error.is_some() || !p.reconciled_clean || p.pending_adoption > 0;
                Some(MarkdownCheckTarget {
                    project_id: p.project.id.clone(),
                    epoch,
                    root,
                    prev_stamp,
                    known_rel_paths,
                    dirty_on_any_change,
                })
            })
            .collect()
    }

    fn apply_md_stamp_check(
        &mut self,
        updates: Vec<(String, u64, Arc<MarkdownStamp>, bool)>,
        cx: &mut Context<Self>,
    ) {
        for (project_id, epoch, stamp, needs_refresh) in updates {
            let Some(proj) = self
                .model
                .snapshot
                .projects
                .iter()
                .find(|p| p.project.id == project_id)
            else {
                continue;
            };
            if proj.lock_busy || self.model.pending_changes.has_project(&project_id) {
                continue;
            }
            if self.md_stamp_epochs.get(&project_id).copied().unwrap_or(0) != epoch {
                continue;
            }
            if self
                .unanswered_writes
                .iter()
                .any(|w| w.as_deref() == Some(project_id.as_str()))
            {
                continue;
            }
            self.md_stamps.insert(project_id.clone(), stamp);
            if needs_refresh {
                self.request_refresh_project(&project_id, cx);
            }
        }
    }

    fn sync_md_check_task(&mut self, cx: &mut Context<Self>) {
        let markdown_ids: HashSet<String> = self
            .model
            .snapshot
            .projects
            .iter()
            .filter(|p| p.project.backend == BackendKind::Markdown)
            .map(|p| p.project.id.clone())
            .collect();
        self.md_stamps.retain(|id, _| markdown_ids.contains(id));
        self.md_known_rel_paths
            .retain(|id, _| markdown_ids.contains(id));
        self.md_stamp_epochs
            .retain(|id, _| markdown_ids.contains(id));
        let updates: Vec<_> = self
            .model
            .snapshot
            .projects
            .iter()
            .filter(|p| p.project.backend == BackendKind::Markdown)
            .map(|p| {
                (
                    p.project.id.clone(),
                    p.project.path.clone(),
                    p.known_paths.clone(),
                    p.md_stamp.clone(),
                )
            })
            .collect();
        for (id, root, known_paths, md_stamp) in updates {
            if let Some(root) = root {
                self.md_known_rel_paths
                    .insert(id.clone(), relative_known_paths(&root, &known_paths));
            }
            if let Some(stamp) = md_stamp {
                self.md_stamps.insert(id.clone(), stamp);
                self.bump_md_stamp_epoch(&id);
            }
        }
        if !self.config.enable_watcher || markdown_ids.is_empty() {
            self.md_check_task = None;
            return;
        }
        if self.md_check_task.is_some() {
            return;
        }
        self.md_check_task = Some(cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(MARKDOWN_FALLBACK_INTERVAL)
                    .await;
                let targets = match weak.read_with(cx, |this, _| this.markdown_check_targets()) {
                    Ok(targets) => targets,
                    Err(_) => break,
                };
                if targets.is_empty() {
                    continue;
                }
                let updates: Vec<(String, u64, Arc<MarkdownStamp>, bool)> = cx
                    .background_executor()
                    .spawn(async move {
                        let mut changed = Vec::new();
                        for target in targets {
                            let Some(current) = MarkdownStamp::scan_if_changed(
                                &target.root,
                                target.prev_stamp.as_deref(),
                            ) else {
                                continue;
                            };
                            let needs_refresh = current.has_relevant_change(
                                &target.root,
                                target.prev_stamp.as_deref(),
                                &target.known_rel_paths,
                                target.dirty_on_any_change,
                            );
                            changed.push((
                                target.project_id,
                                target.epoch,
                                Arc::new(current),
                                needs_refresh,
                            ));
                        }
                        changed
                    })
                    .await;
                if updates.is_empty() {
                    continue;
                }
                if weak
                    .update(cx, |this, cx| this.apply_md_stamp_check(updates, cx))
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    fn sync_watcher_project(&mut self, project_id: &str) {
        let update = self
            .model
            .snapshot
            .projects
            .iter()
            .find(|p| p.project.id == project_id)
            .map(|proj| {
                (
                    proj.project.backend,
                    proj.project.path.clone(),
                    proj.known_paths.clone(),
                    proj.db_stamp.clone(),
                    proj.md_stamp.clone(),
                )
            });
        if let Some((backend, path, known_paths, db_stamp, md_stamp)) = update {
            match backend {
                BackendKind::Markdown => {
                    if let Some(root) = path.as_deref() {
                        self.md_known_rel_paths.insert(
                            project_id.to_string(),
                            relative_known_paths(root, &known_paths),
                        );
                    }
                    if let Some(stamp) = md_stamp {
                        self.md_stamps.insert(project_id.to_string(), stamp);
                        self.bump_md_stamp_epoch(project_id);
                    }
                    if let Some(watcher) = self.watcher.as_mut() {
                        watcher.set_known_paths(project_id, known_paths);
                    }
                }
                BackendKind::LocalDb => {
                    if let Some(stamp) = db_stamp {
                        self.db_stamps.insert(project_id.to_string(), stamp);
                        self.bump_db_stamp_epoch(project_id);
                    }
                }
                BackendKind::Remote => {}
            }
        }
    }

    fn sync_lock_retries(
        &mut self,
        answered_project: Option<&str>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.lock_retry_state.is_empty()
            && !self.model.snapshot.projects.iter().any(|p| p.lock_busy)
        {
            return;
        }
        let now = Instant::now();
        let mut active_ids = HashSet::new();
        for proj in &self.model.snapshot.projects {
            let id = &proj.project.id;
            active_ids.insert(id.clone());
            if proj.lock_busy {
                match self.lock_retry_state.get(id).copied() {
                    Some(LockRetryEntry {
                        next_at: Some(retry_at),
                        ..
                    }) if retry_at > now => {}
                    Some(LockRetryEntry { next_at: None, .. })
                        if answered_project != Some(id.as_str()) => {}
                    Some(LockRetryEntry { attempts, .. }) => {
                        let next_attempts = attempts.saturating_add(1);
                        let delay = self
                            .lock_retry_base
                            .saturating_mul(1u32 << (next_attempts - 1).min(5))
                            .min(PROJECT_LOCK_RETRY_MAX);
                        self.lock_retry_state.insert(
                            id.clone(),
                            LockRetryEntry {
                                attempts: next_attempts,
                                next_at: Some(now + delay),
                            },
                        );
                    }
                    None => {
                        let delay = self.lock_retry_base.min(PROJECT_LOCK_RETRY_MAX);
                        self.lock_retry_state.insert(
                            id.clone(),
                            LockRetryEntry {
                                attempts: 1,
                                next_at: Some(now + delay),
                            },
                        );
                    }
                }
            } else {
                self.lock_retry_state.remove(id);
            }
        }
        self.lock_retry_state
            .retain(|id, _| active_ids.contains(id));
        self.schedule_next_lock_retry(window, cx);
    }

    fn schedule_next_lock_retry(&mut self, window: &Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        let next = self
            .lock_retry_state
            .values()
            .filter_map(|entry| entry.next_at)
            .min();
        if next == self.lock_retry_deadline {
            return;
        }
        self.lock_retry_deadline = next;
        let Some(deadline) = next else {
            self.lock_retry_task = None;
            return;
        };
        let wait = deadline.saturating_duration_since(now);
        self.lock_retry_task = Some(cx.spawn_in(window, async move |weak, cx| {
            cx.background_executor().timer(wait).await;
            let _ = update_here(&weak, cx, |this, window, cx| {
                this.lock_retry_deadline = None;
                this.lock_retry_task = None;
                let now = Instant::now();
                let due: Vec<String> = this
                    .lock_retry_state
                    .iter()
                    .filter(|(_, entry)| entry.next_at.is_some_and(|at| at <= now))
                    .map(|(id, _)| id.clone())
                    .collect();
                let today = this.today();
                for project_id in due {
                    if let Some(entry) = this.lock_retry_state.get_mut(&project_id) {
                        entry.next_at = None;
                    }
                    let generation = this.model.next_project_gen(&project_id);
                    this.send_worker(WorkerCommand::RetryRefreshProject {
                        project_id,
                        generation,
                        today,
                    });
                }
                this.schedule_next_lock_retry(window, cx);
                cx.notify();
            });
        }));
    }

    fn task_label(&self, project_id: &str, uid: &str) -> String {
        if let Some(row) = self
            .model
            .project_snapshot(project_id)
            .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == uid))
        {
            if row.summary.key.number == 0 {
                return if row.summary.title.trim().is_empty() {
                    "a task waiting for a number".into()
                } else {
                    row.summary.title.clone()
                };
            }
            let key = row.summary.key.to_string();
            return if row.summary.title.trim().is_empty() {
                key
            } else {
                format!("{key} ({})", row.summary.title)
            };
        }
        if let Some(editor) = self.detail_editor.as_ref()
            && editor.matches(project_id, uid)
        {
            let task = &editor.detail.task;
            if task.key.number == 0 {
                return if task.title.trim().is_empty() {
                    "a task waiting for a number".into()
                } else {
                    task.title.clone()
                };
            }
            let key = task.key.to_string();
            return if task.title.trim().is_empty() {
                key
            } else {
                format!("{key} ({})", task.title)
            };
        }
        uid.to_string()
    }

    fn project_label(&self, project_id: &str) -> String {
        self.model
            .project_snapshot(project_id)
            .map(ProjectSnapshot::display_name)
            .unwrap_or_else(|| project_id.to_string())
    }

    fn internal_create_alert(
        &self,
        project_id: &str,
        title: Option<&str>,
        may_be_saved: bool,
    ) -> String {
        let project = self.project_label(project_id);
        match (title.map(str::trim).filter(|t| !t.is_empty()), may_be_saved) {
            (Some(title), true) => format!(
                "New task \"{title}\" may not have been saved after an internal error. Refreshing {project} — check the list before trying again."
            ),
            (Some(title), false) => format!(
                "New task \"{title}\" was not saved after an internal error. Refreshing {project}."
            ),
            (None, true) => format!(
                "A new task in {project} may not have been saved after an internal error. Refreshing {project} — check the list before trying again."
            ),
            (None, false) => format!(
                "A new task in {project} was not saved after an internal error. Refreshing {project}."
            ),
        }
    }

    fn internal_task_alert(&self, project_id: &str, uid: &str, may_be_saved: bool) -> String {
        let label = self.task_label(project_id, uid);
        let project = self.project_label(project_id);
        if may_be_saved {
            format!(
                "Your change to {label} may not have been saved after an internal error. Refreshing {project} — check the task before trying again."
            )
        } else {
            format!(
                "Your change to {label} was not saved after an internal error. Refreshing {project}."
            )
        }
    }

    fn internal_project_alert(&self, project_id: &str, may_be_saved: bool) -> String {
        let project = self.project_label(project_id);
        if may_be_saved {
            format!(
                "Your change in {project} may not have been saved after an internal error. Refreshing {project} — check before trying again."
            )
        } else {
            format!(
                "Your change in {project} was not saved after an internal error. Refreshing {project}."
            )
        }
    }

    fn internal_external_edit_alert(
        &self,
        project_id: &str,
        uid: &str,
        path: &Path,
        may_be_saved: bool,
    ) -> String {
        let label = self.task_label(project_id, uid);
        let project = self.project_label(project_id);
        let status = if may_be_saved {
            "may not have been saved"
        } else {
            "was not saved"
        };
        format!(
            "Your external edit to {label} {status} after an internal error. Refreshing {project} — your edit is kept in {}.",
            path.display()
        )
    }

    fn push_persistent_alert(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        if let Some(existing) = self
            .persistent_alerts
            .iter_mut()
            .find(|a| a.message == message)
        {
            existing.count = existing.count.saturating_add(1);
            cx.notify();
            return;
        }
        let id = self.next_alert_id;
        self.next_alert_id = self.next_alert_id.saturating_add(1);
        self.persistent_alerts.push(PersistentAlert {
            id,
            message,
            count: 1,
        });
        cx.notify();
    }

    fn render_persistent_alerts(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.persistent_alerts.is_empty() {
            return None;
        }
        let palette = self.palette;
        let alerts: Vec<AnyElement> = self
            .persistent_alerts
            .iter()
            .map(|alert| {
                let alert_id = alert.id;
                let message = alert.display_message();
                let weak_dismiss = cx.weak_entity();
                let dismiss_btn = accessible_button(
                    div().id(format!("persistent-alert-dismiss-{alert_id}")),
                    format!("Dismiss alert: {message}"),
                    true,
                    &palette,
                    move |window, cx| {
                        let was_control = is_cadet_control_context(window);
                        let _ = weak_dismiss.update(cx, |this, cx| {
                            this.persistent_alerts.retain(|a| a.id != alert_id);
                            if was_control && !window.has_active_dialog(cx) {
                                this.focus_handle.focus(window, cx);
                                this.remember_root_focus();
                            }
                            cx.notify();
                        });
                    },
                )
                .flex_shrink_0()
                .h(px(22.))
                .px(px(8.))
                .gap(px(4.))
                .rounded(px(4.))
                .bg(palette.danger.alpha(0.18))
                .border_1()
                .border_color(palette.danger.alpha(0.5))
                .flex()
                .items_center()
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text_primary)
                .hover(|s| s.bg(palette.danger.alpha(0.28)))
                .child(svg_icon("icons/x.svg", 10., palette.text_primary))
                .child("Dismiss");
                h_flex()
                    .id(format!("persistent-alert-{alert_id}"))
                    .role(Role::Alert)
                    .w_full()
                    .px(px(10.))
                    .py(px(6.))
                    .gap(px(8.))
                    .items_center()
                    .justify_between()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(palette.danger.alpha(0.45))
                    .bg(palette
                        .danger
                        .alpha(if palette.is_dark { 0.1 } else { 0.08 }))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(6.))
                            .items_center()
                            .child(svg_icon("icons/triangle-alert.svg", 13., palette.danger))
                            .child(
                                live_alert(format!("persistent-alert-msg-{alert_id}"), message)
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.))
                                    .text_color(palette.text_primary),
                            ),
                    )
                    .child(dismiss_btn)
                    .into_any_element()
            })
            .collect();
        Some(
            v_flex()
                .id("persistent-alerts-bar")
                .role(Role::Region)
                .aria_label("Alerts")
                .flex_shrink_0()
                .w_full()
                .max_h(px(180.))
                .overflow_y_scroll()
                .px(px(16.))
                .pt(px(8.))
                .pb(px(4.))
                .gap(px(6.))
                .bg(palette.canvas)
                .children(alerts)
                .into_any_element(),
        )
    }

    fn next_grace_deadline(&mut self, now: i64) -> Option<i64> {
        let mut active_ids = HashSet::new();
        let mut earliest: Option<i64> = None;
        for proj in &self.model.snapshot.projects {
            let Some(since_ms) = proj.earliest_pending_since_ms else {
                continue;
            };
            let id = &proj.project.id;
            active_ids.insert(id.clone());
            let raw_deadline = since_ms.saturating_add(GRACE_MS + 1_000);
            let deadline = if raw_deadline > now {
                self.grace_retry_state.remove(id);
                raw_deadline
            } else {
                match self.grace_retry_state.get(id).copied() {
                    Some((prev_since, _, retry_ms)) if prev_since == since_ms && retry_ms > now => {
                        retry_ms
                    }
                    Some((prev_since, attempts, _)) if prev_since == since_ms => {
                        let next_attempts = attempts.saturating_add(1);
                        let backoff_ms = (5_000i64 << (next_attempts - 1).min(4)).min(60_000);
                        let retry_ms = now.saturating_add(backoff_ms);
                        self.grace_retry_state
                            .insert(id.clone(), (since_ms, next_attempts, retry_ms));
                        retry_ms
                    }
                    _ => {
                        let retry_ms = now.saturating_add(5_000);
                        self.grace_retry_state
                            .insert(id.clone(), (since_ms, 1, retry_ms));
                        retry_ms
                    }
                }
            };
            earliest = Some(match earliest {
                Some(cur) => cur.min(deadline),
                None => deadline,
            });
        }
        self.grace_retry_state
            .retain(|id, _| active_ids.contains(id));
        earliest
    }

    fn schedule_grace_timer(&mut self, window: &Window, cx: &mut Context<Self>) {
        let now = now_ms();
        let next = self.next_grace_deadline(now);
        if next == self.grace_deadline_ms {
            return;
        }
        self.grace_deadline_ms = next;
        let Some(deadline) = next else {
            self.grace_task = None;
            return;
        };
        let wait_ms = (deadline - now).max(0) as u64;
        self.grace_task = Some(cx.spawn_in(window, async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(wait_ms))
                .await;
            let _ = update_here(&weak, cx, |this, _, cx| {
                this.grace_deadline_ms = None;
                this.grace_task = None;
                let now = now_ms();
                let due_projects: Vec<String> = this
                    .model
                    .snapshot
                    .projects
                    .iter()
                    .filter(|p| {
                        let Some(since_ms) = p.earliest_pending_since_ms else {
                            return false;
                        };
                        match this.grace_retry_state.get(&p.project.id) {
                            Some((_, _, retry_ms)) => *retry_ms <= now,
                            None => since_ms.saturating_add(GRACE_MS + 1_000) <= now,
                        }
                    })
                    .map(|p| p.project.id.clone())
                    .collect();
                if due_projects.is_empty() {
                    this.request_refresh_workspace(cx);
                } else {
                    for project_id in due_projects {
                        this.request_refresh_project(&project_id, cx);
                    }
                }
            });
        }));
    }

    fn scroll_selection_into_view(&self) {
        if let Some(child_idx) = selected_child_index(&self.model) {
            self.list_scroll_handle.scroll_to_item(child_idx);
        }
    }

    pub fn dismiss_toast(&mut self, cx: &mut Context<Self>) {
        self.toast = None;
        self.toast_task = None;
        self.model.transient_toast = None;
        cx.notify();
    }

    fn show_toast(&mut self, message: impl Into<String>, is_error: bool, cx: &mut Context<Self>) {
        let msg = message.into();
        self.model.transient_toast = Some(msg.clone());
        self.toast = Some(ToastState {
            message: msg,
            is_error,
        });
        self.toast_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(TOAST_DURATION).await;
            let _ = weak.update(cx, |this, cx| {
                this.toast = None;
                this.model.transient_toast = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn save_prefs(&mut self, cx: &mut Context<Self>) {
        if self.prefs.save_blocked {
            return;
        }
        self.prefs_save_dirty = true;
        if self.prefs_save_task.is_some() {
            return;
        }
        self.prefs_save_dirty = false;
        let prefs = self.prefs.clone();
        self.prefs.list_edited = false;
        let home = self.config.cadet_home.clone();
        self.prefs_save_task = Some(cx.spawn(async move |weak, cx| {
            let mut next = Some((prefs, home));
            while let Some((prefs, home)) = next.take() {
                let result = cx
                    .background_executor()
                    .spawn(
                        async move { prefs.save_to(&home).map_err(|err| (err, prefs.list_edited)) },
                    )
                    .await;
                let more = weak.update(cx, |this, cx| {
                    match result {
                        Ok(()) => this.prefs_notice = None,
                        Err((err, list_edited)) => {
                            this.prefs.list_edited |= list_edited;
                            this.prefs_notice =
                                Some(format!("failed to save desktop preferences: {err}"));
                        }
                    }
                    let follow_up = if this.prefs_save_dirty && !this.prefs.save_blocked {
                        this.prefs_save_dirty = false;
                        let prefs = this.prefs.clone();
                        this.prefs.list_edited = false;
                        Some((prefs, this.config.cadet_home.clone()))
                    } else {
                        this.prefs_save_task = None;
                        None
                    };
                    cx.notify();
                    follow_up
                });
                next = more.ok().flatten();
            }
        }));
    }

    fn collect_notices(&self) -> Vec<String> {
        let mut notices = Vec::new();
        if let Some(msg) = &self.prefs_notice {
            notices.push(msg.clone());
        }
        if let Some(msg) = &self.watcher_notice {
            notices.push(msg.clone());
        }
        if let Some(watcher) = &self.watcher {
            for (proj, err) in watcher.errors() {
                notices.push(format!("Watcher ({proj}): {err}"));
            }
        }
        if let Some(msg) = self.shortcuts.persistence_notice() {
            notices.push(msg);
        }
        if let Some(msg) = self.shortcuts.global_activator_notice() {
            notices.push(format!("Global hotkey unavailable: {msg}"));
        }
        notices
    }

    fn main_pane_size(&self, window: &Window) -> gpui::Size<gpui::Pixels> {
        let viewport = window.viewport_size();
        let sidebar = if self.model.sidebar_collapsed {
            0.0
        } else {
            f32::from(self.prefs.sidebar_width)
        };
        size(
            px((f32::from(viewport.width) - sidebar).max(0.0)),
            viewport.height,
        )
    }

    fn render_detail_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Route::Detail(task_ref) = self.model.route.clone() else {
            return div().into_any_element();
        };
        let proj = self.model.project_snapshot(&task_ref.project_id);
        let project_tasks = proj.map(|p| p.tasks.as_slice()).unwrap_or(&[]);
        let weak = cx.weak_entity();
        let load_error = self
            .detail_load_error
            .as_ref()
            .filter(|err| err.matches(&task_ref.project_id, &task_ref.uid))
            .map(|err| err.message.as_str());
        render_detail_view(DetailViewProps {
            model: &self.model,
            task_ref: &task_ref,
            editor: self.detail_editor.as_ref(),
            load_error,
            project_tasks,
            today: self.today(),
            blocked: self.render_edit_block(&task_ref.project_id, &weak),
            palette: &self.palette,
            pane_size: self.main_pane_size(window),
            shortcuts: &self.shortcuts,
            weak,
            cx,
        })
    }

    fn render_edit_block(
        &self,
        project_id: &str,
        weak: &gpui::WeakEntity<Self>,
    ) -> Option<AnyElement> {
        if !self.queue_enabled(project_id)
            && let Some(notice) = self.model.project_notice(project_id)
        {
            return Some(render_remote_notice(
                notice,
                self.today(),
                &self.palette,
                weak,
            ));
        }
        let reason = self.model.edit_block(project_id)?;
        let is_error = self.model.removed_project.as_deref() == Some(project_id);
        Some(banner_box(
            &format!("banner-edit-block-{project_id}"),
            reason,
            is_error,
            None,
            &self.palette,
        ))
    }

    fn render_toast(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let toast = self.toast.as_ref()?;
        let palette = self.palette;
        let accent = if toast.is_error {
            palette.danger
        } else {
            palette.accent
        };
        let weak_close = cx.weak_entity();
        let message = if toast.is_error {
            live_alert("toast-message", toast.message.clone())
        } else {
            live_status("toast-message", toast.message.clone())
        }
        .flex_1()
        .min_w_0()
        .text_size(px(12.))
        .text_color(palette.text_primary);
        Some(
            div()
                .id("cadet-toast")
                .role(Role::Region)
                .aria_label("Notification")
                .absolute()
                .right(px(16.))
                .bottom(px(16.))
                .max_w(px(420.))
                .px(px(12.))
                .py(px(8.))
                .rounded(px(7.))
                .border_1()
                .border_color(accent.alpha(0.5))
                .bg(palette.surface_elevated)
                .shadow_md()
                .child(
                    h_flex()
                        .gap(px(8.))
                        .items_center()
                        .child(div().size(px(6.)).flex_shrink_0().rounded_full().bg(accent))
                        .child(message)
                        .child(
                            accessible_button(
                                div().id("toast-dismiss-btn"),
                                "Dismiss notification",
                                true,
                                &palette,
                                move |window, cx| {
                                    let was_control = is_cadet_control_context(window);
                                    let _ = weak_close.update(cx, |this, cx| {
                                        this.toast = None;
                                        this.toast_task = None;
                                        this.model.transient_toast = None;
                                        if was_control && !window.has_active_dialog(cx) {
                                            this.focus_handle.focus(window, cx);
                                            this.remember_root_focus();
                                        }
                                        cx.notify();
                                    });
                                },
                            )
                            .size(px(18.))
                            .flex_shrink_0()
                            .rounded(px(4.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(palette.surface_hover))
                            .child(svg_icon(
                                "icons/x.svg",
                                11.,
                                palette.text_muted,
                            )),
                        ),
                )
                .into_any_element(),
        )
    }
}

impl Focusable for CadetWindow {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for CadetWindow {
    fn drop(&mut self) {
        self.external_edits.borrow_mut().recover_window_merging();
    }
}

impl Render for CadetWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if window.window_handle() == self.window_handle {
            let dialog_open = window.has_active_dialog(cx);
            if dialog_open {
                self.dialog_was_open = true;
            } else if self.dialog_was_open {
                self.dialog_was_open = false;
                self.restore_keyboard_focus(window, cx);
            } else if window.focused(cx).is_none() {
                self.focus_handle.focus(window, cx);
                self.remember_root_focus();
            } else {
                self.snapshot_page_focus(window, cx);
            }
        }
        let palette = self.palette;
        let weak = cx.weak_entity();
        let notices = self.collect_notices();
        let today = self.today();

        let main_pane = if self.sync_page_open {
            crate::views::sync::page(
                &self.model,
                self.main_pane_size(window),
                &palette,
                weak.clone(),
            )
        } else {
            match self.model.route {
                Route::List => render_list_view(ListViewProps {
                    model: &self.model,
                    items: &self.prefs.list,
                    width: f32::from(self.main_pane_size(window).width),
                    palette: &palette,
                    search_input: &self.search_input,
                    scroll_handle: &self.list_scroll_handle,
                    today,
                    active_requests: self.active_requests,
                    notices: &notices,
                    root_focused: self.focus_handle.is_focused(window),
                    shortcuts: &self.shortcuts,
                    weak: weak.clone(),
                    cx,
                }),
                Route::Detail(_) => self.render_detail_pane(window, cx),
            }
        };

        let toast = self.render_toast(cx);
        let weak_sidebar_toggle = weak.clone();
        let weak_palette = weak.clone();
        let sync_status = crate::views::sync::status_button(
            &self.model,
            self.sync_page_open,
            &palette,
            weak.clone(),
        );
        let sidebar_icon = if self.model.sidebar_collapsed {
            "icons/panel-left-open.svg"
        } else {
            "icons/panel-left-close.svg"
        };
        let sidebar_toggle_label = if self.model.sidebar_collapsed {
            "Show sidebar"
        } else {
            "Hide sidebar"
        };
        let sidebar_toggle_shortcut =
            self.shortcuts
                .primary_shortcut_label(CTX_APP, AppAction::ToggleSidebar.id(), cx);
        let palette_shortcut =
            self.shortcuts
                .primary_shortcut_label(CTX_APP, AppAction::CommandPalette.id(), cx);
        let title_bar = TitleBar::new()
            .on_close_window(cx.listener(|this, _, window, cx| {
                this.leave(Leave::CloseWindow, window, cx);
            }))
            .bg(palette.sidebar)
            .border_color(palette.border_subtle)
            .child(
                h_flex()
                    .w_full()
                    .h_full()
                    .pr(px(12.))
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .child(
                                accessible_disclosure(
                                    div().id("titlebar-sidebar-toggle-btn"),
                                    sidebar_toggle_label,
                                    !self.model.sidebar_collapsed,
                                    true,
                                    &palette,
                                    move |_, cx| {
                                        let _ = weak_sidebar_toggle.update(cx, |this, cx| {
                                            this.toggle_sidebar(cx);
                                        });
                                    },
                                )
                                .debug_selector(|| "titlebar-sidebar-toggle-btn".to_string())
                                .when_some(sidebar_toggle_shortcut, |el, shortcut| {
                                    el.aria_keyshortcuts(shortcut)
                                })
                                .size(px(24.))
                                .rounded(px(5.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(palette.surface_hover))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .child(svg_icon(
                                    sidebar_icon,
                                    14.,
                                    palette.text_secondary,
                                )),
                            )
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .child(svg_icon(LOGO_PATH, 14., palette.text_primary))
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(palette.text_primary)
                                            .child("Cadet"),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap(px(7.))
                            .items_center()
                            .when_some(sync_status, |bar, status| bar.child(status))
                            .child(
                                accessible_button(
                                    h_flex().id("titlebar-palette-btn"),
                                    "Command palette",
                                    true,
                                    &palette,
                                    move |window, cx| {
                                        let _ = weak_palette.update(cx, |this, cx| {
                                            this.handle_app_action(
                                                AppAction::CommandPalette,
                                                Some(window),
                                                cx,
                                            );
                                        });
                                    },
                                )
                                .debug_selector(|| "titlebar-palette-btn".to_string())
                                .when_some(palette_shortcut, |el, shortcut| {
                                    el.aria_keyshortcuts(shortcut)
                                })
                                .h(px(22.))
                                .px(px(6.))
                                .gap(px(6.))
                                .items_center()
                                .rounded(px(5.))
                                .hover(|s| s.bg(palette.surface_hover))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(palette.text_muted)
                                        .child("Commands"),
                                )
                                .child(kbd_hint("⌘K", &palette)),
                            ),
                    ),
            );

        let is_resizing_sidebar = self.sidebar_drag.is_some();
        let sidebar_width = f32::from(self.prefs.sidebar_width);
        let max_sidebar_width =
            Self::max_sidebar_width_for(f32::from(window.viewport_size().width)).max(sidebar_width);
        let accent = palette.accent;
        let weak_inc = weak.clone();
        let weak_dec = weak.clone();
        let weak_set = weak.clone();
        let resize_handle = div()
            .id("sidebar-resize-handle")
            .debug_selector(|| "sidebar-resize-handle".to_string())
            .role(Role::Splitter)
            .aria_label("Resize sidebar")
            .aria_orientation(accesskit::Orientation::Vertical)
            .aria_min_numeric_value(f64::from(MIN_SIDEBAR_WIDTH))
            .aria_max_numeric_value(f64::from(max_sidebar_width))
            .aria_numeric_value(f64::from(self.prefs.sidebar_width))
            .aria_numeric_value_step(f64::from(SIDEBAR_RESIZE_STEP))
            .key_context(CADET_CONTROL_CONTEXT)
            .focusable()
            .tab_stop(true)
            .focus_visible(move |s| s.bg(accent))
            .w(px(5.))
            .ml(px(-3.))
            .mr(px(-2.))
            .h_full()
            .flex_shrink_0()
            .flex()
            .justify_center()
            .cursor(CursorStyle::ResizeLeftRight)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                    if event.click_count >= 2 {
                        this.reset_sidebar_width(cx);
                    } else {
                        this.start_sidebar_resize(f32::from(event.position.x), cx);
                    }
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                let viewport_w = f32::from(window.viewport_size().width);
                match event.keystroke.key.as_str() {
                    "left" => {
                        this.adjust_sidebar_width(-SIDEBAR_RESIZE_STEP, viewport_w, cx);
                        cx.stop_propagation();
                    }
                    "right" => {
                        this.adjust_sidebar_width(SIDEBAR_RESIZE_STEP, viewport_w, cx);
                        cx.stop_propagation();
                    }
                    "home" => {
                        this.set_sidebar_width(f32::from(MIN_SIDEBAR_WIDTH), viewport_w, cx);
                        cx.stop_propagation();
                    }
                    "end" => {
                        this.set_sidebar_width(f32::from(MAX_SIDEBAR_WIDTH), viewport_w, cx);
                        cx.stop_propagation();
                    }
                    "enter" | "0" => {
                        this.reset_sidebar_width(cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }))
            .on_a11y_action(accesskit::Action::Increment, move |_, window, cx| {
                let viewport_w = f32::from(window.viewport_size().width);
                let _ = weak_inc.update(cx, |this, cx| {
                    this.adjust_sidebar_width(SIDEBAR_RESIZE_STEP, viewport_w, cx);
                });
            })
            .on_a11y_action(accesskit::Action::Decrement, move |_, window, cx| {
                let viewport_w = f32::from(window.viewport_size().width);
                let _ = weak_dec.update(cx, |this, cx| {
                    this.adjust_sidebar_width(-SIDEBAR_RESIZE_STEP, viewport_w, cx);
                });
            })
            .on_a11y_action(accesskit::Action::SetValue, move |data, window, cx| {
                let Some(accesskit::ActionData::NumericValue(value)) = data else {
                    return;
                };
                let viewport_w = f32::from(window.viewport_size().width);
                let _ = weak_set.update(cx, |this, cx| {
                    this.set_sidebar_width(*value as f32, viewport_w, cx);
                });
            })
            .child(
                div()
                    .w(px(2.))
                    .h_full()
                    .bg(if is_resizing_sidebar {
                        palette.accent
                    } else {
                        gpui::transparent_black()
                    })
                    .hover(|s| s.bg(palette.accent.alpha(0.7))),
            );

        let persistent_alerts = self.render_persistent_alerts(cx);
        let body = h_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .when(!self.model.sidebar_collapsed, |el| {
                el.child(render_sidebar(SidebarProps {
                    model: &self.model,
                    palette: &palette,
                    theme_mode: self.prefs.theme_mode,
                    width: sidebar_width,
                    today,
                    shortcuts: &self.shortcuts,
                    weak,
                    cx,
                }))
                .child(resize_handle)
            })
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .when_some(persistent_alerts, |el, alerts| el.child(alerts))
                    .child(main_pane),
            );

        let content = v_flex()
            .id("cadet-window-root")
            .role(Role::Main)
            .aria_label("Cadet workspace")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .min_h_0()
            .bg(palette.canvas)
            .text_color(palette.text_primary)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if window.has_active_dialog(cx) {
                    return;
                }
                let keystroke = &event.keystroke;
                if !is_cadet_control_context(window) {
                    if this.sync_page_open
                        && this.focus_handle.is_focused(window)
                        && keystroke.key == "escape"
                        && !keystroke.modifiers.modified()
                    {
                        this.set_sync_page(false, window, cx);
                        cx.stop_propagation();
                    }
                    return;
                }
                if !event.is_held
                    && this.shortcuts.matches_text_editing_binding(
                        CTX_APP,
                        AppAction::Undo.id(),
                        keystroke,
                        cx,
                    )
                {
                    this.handle_app_action(AppAction::Undo, Some(window), cx);
                    cx.stop_propagation();
                } else if keystroke.key == "escape" && !keystroke.modifiers.modified() {
                    this.focus_list(window, cx);
                    cx.stop_propagation();
                }
            }))
            .when(is_resizing_sidebar, |el| {
                el.cursor(CursorStyle::ResizeLeftRight)
            })
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if this.sidebar_drag.is_none() {
                    return;
                }
                if event.pressed_button != Some(MouseButton::Left) {
                    this.finish_sidebar_resize(cx);
                    return;
                }
                this.update_sidebar_resize(
                    f32::from(event.position.x),
                    f32::from(window.viewport_size().width),
                    cx,
                );
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.finish_sidebar_resize(cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.finish_sidebar_resize(cx);
                }),
            )
            .child(title_bar)
            .child(body)
            .when_some(toast, |el, toast_el| el.child(toast_el));

        ShortcutHost::new(
            self.shortcuts.registry.clone(),
            ShortcutHintOverlay::new(self.shortcuts.hint_presenter.clone(), content),
        )
    }
}

type FileState = Option<(u64, Option<SystemTime>)>;

fn settings_state(home: &Path) -> [FileState; 2] {
    ["config.toml", "credentials.toml"].map(|name| {
        let meta = std::fs::metadata(home.join(name)).ok()?;
        Some((meta.len(), meta.modified().ok()))
    })
}

fn format_nav_target(nav: &NavTarget) -> String {
    match nav {
        NavTarget::Smart(view) => format!("smart:{}", view.key()),
        NavTarget::Project(id) => format!("project:{id}"),
    }
}

fn parse_nav_target(raw: &str) -> Option<NavTarget> {
    if let Some(key) = raw.strip_prefix("smart:") {
        return match key {
            "active" => Some(NavTarget::Smart(SmartView::Active)),
            "eligible" => Some(NavTarget::Smart(SmartView::Eligible)),
            "overdue" => Some(NavTarget::Smart(SmartView::Overdue)),
            "all" => Some(NavTarget::Smart(SmartView::All)),
            _ => None,
        };
    }
    raw.strip_prefix("project:")
        .filter(|id| !id.is_empty())
        .map(|id| NavTarget::Project(id.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{CadetService, CreateDraft};
    use cadet_core::TaskKey;
    use cadet_registry::{Project, Registry};
    use gpui::{AnyWindowHandle, Keystroke, TestAppContext, VisualTestContext};
    use gpui_component::Root;
    use std::path::{Path, PathBuf};

    fn test_today() -> jiff::civil::Date {
        jiff::civil::date(2026, 8, 10)
    }

    fn write_project_toml(path: &Path, id: &str, name: &str, prefix: &str, workflow: &str) {
        let src = format!(
            "[project]\nid = \"{id}\"\nname = \"{name}\"\nprefix = \"{prefix}\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\n{workflow}\n"
        );
        std::fs::write(path, src).unwrap();
    }

    fn wait_until(
        vcx: &mut VisualTestContext,
        timeout: Duration,
        mut pred: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        let deadline = Instant::now() + timeout.max(Duration::from_secs(15));
        loop {
            vcx.run_until_parked();
            if pred(vcx) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for expected desktop state"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn open_test_window(
        cadet_home: PathBuf,
        cx: &mut TestAppContext,
    ) -> (Entity<CadetWindow>, AnyWindowHandle, VisualTestContext) {
        cx.executor().allow_parking();
        cx.update(gpui_component::init);
        let config = DesktopConfig {
            cadet_home,
            enable_global_hotkeys: false,
            enable_watcher: false,
            watcher_poll_interval: None,
        };
        let mut view_slot = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| {
                let mut win = CadetWindow::new(config, window, cx);
                win.set_today_override(Some(test_today()));
                win
            });
            view_slot = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = view_slot.unwrap();
        let handle: AnyWindowHandle = window.into();
        let vcx = VisualTestContext::from_window(handle, cx);
        (view, handle, vcx)
    }

    fn seed_md_and_db() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("cadet");
        let md_dir = root.join("md");
        let db_path = root.join("local.db");
        std::fs::create_dir_all(&md_dir).unwrap();
        let std_wf =
            "states = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]";
        write_project_toml(&md_dir.join("project.toml"), "md", "Markdown", "MD", std_wf);
        write_project_toml(
            &db_path.with_extension("toml"),
            "db",
            "Local DB",
            "DB",
            std_wf,
        );
        cadet_backend_local_db::LocalDbBackend::initialize(&cadet_backend_local_db::Place::new(
            db_path.clone(),
            db_path.with_extension("toml"),
        ))
        .unwrap();
        let mut reg = Registry::load_from(home.clone()).unwrap();
        reg.upsert_project(Project {
            id: "md".into(),
            path: Some(md_dir.clone()),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.upsert_project(Project {
            id: "db".into(),
            path: Some(db_path.clone()),
            place: None,
            backend: BackendKind::LocalDb,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.set_default("md").unwrap();
        reg.save().unwrap();
        (dir, home, md_dir, db_path)
    }

    #[gpui::test]
    fn renders_workspace_switches_views_via_chords_and_swaps_detail_context(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        svc.create_task(
            "md",
            CreateDraft {
                title: "First MD".into(),
                ..Default::default()
            },
            test_today(),
        )
        .unwrap();
        svc.create_task(
            "db",
            CreateDraft {
                title: "First DB".into(),
                ..Default::default()
            },
            test_today(),
        )
        .unwrap();

        let (view, handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().snapshot.projects.len() == 2
                    && w.model().smart_view_count(SmartView::Active) == 2
            })
        });

        vcx.update(|window, cx| {
            view.focus_handle(cx).focus(window, cx);
        });
        vcx.simulate_keystrokes("g 1");
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().nav.clone()),
            NavTarget::Project("md".into())
        );
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().selected_task().unwrap().key.clone()),
            TaskKey::new("MD", 1)
        );

        vcx.simulate_keystrokes("g 2");
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().nav.clone()),
            NavTarget::Project("db".into())
        );
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().selected_task().unwrap().key.clone()),
            TaskKey::new("DB", 1)
        );

        vcx.simulate_keystrokes("g a");
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().nav.clone()),
            NavTarget::Smart(SmartView::Active)
        );

        let before_detail =
            view.read_with(&vcx, |w, _| w.model().selected_task().cloned().unwrap());
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().route.clone()),
            Route::Detail(before_detail.clone())
        );
        vcx.simulate_keystrokes("j k");
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().selected_task().cloned()),
            Some(before_detail.clone())
        );

        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().route.clone()),
            Route::List
        );
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().selected_task().cloned()),
            Some(before_detail)
        );
    }

    #[gpui::test]
    fn jk_navigation_and_triage_update_markdown_and_local_db_preserving_due_spelling(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let md1 = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Alpha task".into(),
                    due: Some("2026-08-12".into()),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        svc.create_task(
            "md",
            CreateDraft {
                title: "Beta task".into(),
                ..Default::default()
            },
            test_today(),
        )
        .unwrap();
        let db1 = svc
            .create_task(
                "db",
                CreateDraft {
                    title: "Database task".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let detail = svc.load_task_detail("md", &md1.created.uid).unwrap();
        let md1_path = PathBuf::from(detail.file_path.unwrap());
        let raw = std::fs::read_to_string(&md1_path).unwrap();
        let unpadded = raw.replace("due: 2026-08-12", "due: 2026-8-12");
        assert_ne!(raw, unpadded);
        std::fs::write(&md1_path, unpadded).unwrap();

        let (view, handle, mut vcx) = open_test_window(home.clone(), cx);
        let window_id = handle.window_id();
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 3
            })
        });

        vcx.update(|window, cx| view.focus_handle(cx).focus(window, cx));
        vcx.simulate_keystrokes("g 1");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("j");
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().selected_task().unwrap().key.clone()),
            TaskKey::new("MD", 2)
        );
        vcx.simulate_keystrokes("k");
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().selected_task().unwrap().key.clone()),
            TaskKey::new("MD", 1)
        );

        vcx.simulate_keystrokes("s");
        vcx.run_until_parked();
        assert!(vcx.read(|cx| {
            view.read(cx)
                .shortcuts()
                .registry
                .read(cx)
                .is_window_owned(window_id)
        }));
        vcx.simulate_keystrokes("j enter");
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            std::fs::read_to_string(&md1_path)
                .map(|s| s.contains("state: doing"))
                .unwrap_or(false)
                && !vcx.read(|cx| {
                    view.read(cx)
                        .shortcuts()
                        .registry
                        .read(cx)
                        .is_window_owned(window_id)
                })
        });
        let after_state = std::fs::read_to_string(&md1_path).unwrap();
        assert!(after_state.contains("due: 2026-8-12"), "{after_state}");

        vcx.simulate_keystrokes("p");
        vcx.run_until_parked();
        assert!(vcx.read(|cx| {
            view.read(cx)
                .shortcuts()
                .registry
                .read(cx)
                .is_window_owned(window_id)
        }));
        vcx.simulate_keystrokes("k enter");
        wait_until(&mut vcx, Duration::from_secs(5), |_| {
            std::fs::read_to_string(&md1_path)
                .map(|s| s.contains("priority: high"))
                .unwrap_or(false)
        });
        let after_prio = std::fs::read_to_string(&md1_path).unwrap();
        assert!(after_prio.contains("due: 2026-8-12"), "{after_prio}");

        vcx.simulate_keystrokes("g 2");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("s");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("j enter");
        wait_until(&mut vcx, Duration::from_secs(5), |_| {
            svc.load_task_detail("db", &db1.created.uid)
                .map(|d| d.task.state == "doing")
                .unwrap_or(false)
        });

        vcx.simulate_keystrokes("p");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("j enter");
        wait_until(&mut vcx, Duration::from_secs(5), |_| {
            svc.load_task_detail("db", &db1.created.uid)
                .map(|d| d.task.priority == Priority::Low)
                .unwrap_or(false)
        });

        vcx.dispatch_keystroke(handle, Keystroke::parse("shift-cmd-backspace").unwrap());
        vcx.run_until_parked();
        assert!(vcx.read(|cx| {
            view.read(cx)
                .shortcuts()
                .registry
                .read(cx)
                .is_window_owned(window_id)
        }));
        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        assert!(!vcx.read(|cx| {
            view.read(cx)
                .shortcuts()
                .registry
                .read(cx)
                .is_window_owned(window_id)
        }));
        assert!(svc.load_task_detail("db", &db1.created.uid).is_ok());
    }

    #[gpui::test]
    fn search_input_filters_without_firing_shortcuts_or_delete(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        svc.create_task(
            "md",
            CreateDraft {
                title: "First item".into(),
                ..Default::default()
            },
            test_today(),
        )
        .unwrap();
        svc.create_task(
            "md",
            CreateDraft {
                title: "j k x target".into(),
                ..Default::default()
            },
            test_today(),
        )
        .unwrap();

        let (view, handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 2
            })
        });

        vcx.update(|window, cx| view.focus_handle(cx).focus(window, cx));
        vcx.simulate_keystrokes("g");
        vcx.simulate_keystrokes("/");
        vcx.run_until_parked();
        vcx.simulate_input("j k x");
        vcx.run_until_parked();

        assert_eq!(
            view.read_with(&vcx, |w, cx| w.search_input().read(cx).value().to_string()),
            "j k x"
        );
        let visible = view.read_with(&vcx, |w, _| w.model().flat_visible_tasks());
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].summary.title, "j k x target");
        assert!(!visible[0].is_terminal);

        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-backspace").unwrap());
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, cx| w.search_input().read(cx).value().to_string()),
            ""
        );
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().smart_view_count(SmartView::Active)),
            2
        );
        assert!(!vcx.read(|cx| {
            view.read(cx)
                .shortcuts()
                .registry
                .read(cx)
                .is_window_owned(handle.window_id())
        }));

        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().selected_task().unwrap().key.clone()),
            TaskKey::new("MD", 2)
        );
        vcx.simulate_keystrokes("k");
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().selected_task().unwrap().key.clone()),
            TaskKey::new("MD", 1)
        );
    }

    #[gpui::test]
    fn mark_done_unblocks_dependent_and_reports_restricted_or_missing_terminal(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("cadet");
        let dep_dir = dir.path().join("dep");
        let res_dir = dir.path().join("res");
        let noterm_dir = dir.path().join("noterm");
        for d in [&dep_dir, &res_dir, &noterm_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        write_project_toml(
            &dep_dir.join("project.toml"),
            "dep",
            "Deps",
            "DEP",
            "states = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]",
        );
        write_project_toml(
            &res_dir.join("project.toml"),
            "res",
            "Restricted",
            "RES",
            "states = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\
             [workflow.transitions]\ntodo = [\"doing\"]\ndoing = [\"done\"]\n",
        );
        write_project_toml(
            &noterm_dir.join("project.toml"),
            "noterm",
            "NoTerminal",
            "NT",
            "states = [\"todo\", \"doing\"]\ninitial = \"todo\"\nterminal = []",
        );
        let mut reg = Registry::load_from(home.clone()).unwrap();
        for (id, path) in [
            ("dep", &dep_dir),
            ("res", &res_dir),
            ("noterm", &noterm_dir),
        ] {
            reg.upsert_project(Project {
                id: id.into(),
                path: Some(path.clone()),
                place: None,
                backend: BackendKind::Markdown,
                url: None,
                remote_project: None,
                token_env: None,
                source: None,
                dirs: vec![],
            });
        }
        reg.set_default("dep").unwrap();
        reg.save().unwrap();

        let svc = CadetService::new(home.clone());
        let a = svc
            .create_task(
                "dep",
                CreateDraft {
                    title: "Prerequisite".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let b = svc
            .create_task(
                "dep",
                CreateDraft {
                    title: "Dependent".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        svc.add_dependency("dep", &b.created.uid, &a.created.uid, test_today())
            .unwrap();
        svc.create_task(
            "res",
            CreateDraft {
                title: "Step task".into(),
                ..Default::default()
            },
            test_today(),
        )
        .unwrap();
        svc.create_task(
            "noterm",
            CreateDraft {
                title: "Open task".into(),
                ..Default::default()
            },
            test_today(),
        )
        .unwrap();

        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 4
            })
        });

        vcx.update(|window, cx| view.focus_handle(cx).focus(window, cx));
        vcx.simulate_keystrokes("g 1");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("x");
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .transient_toast
                    .as_deref()
                    .is_some_and(|t| t.contains("Unblocked DEP-2"))
            })
        });
        assert!(view.read_with(&vcx, |w, _| {
            w.model()
                .project_snapshot("dep")
                .unwrap()
                .tasks
                .iter()
                .find(|r| r.summary.uid == b.created.uid)
                .unwrap()
                .is_eligible
        }));

        vcx.simulate_keystrokes("g 2");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("x");
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .transient_toast
                    .as_deref()
                    .is_some_and(|t| t.contains("transition") || t.contains("cannot move"))
            })
        });

        vcx.simulate_keystrokes("g 3");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("x");
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .transient_toast
                    .as_deref()
                    .is_some_and(|t| t.contains("no terminal state"))
            })
        });
    }

    #[gpui::test]
    fn undo_in_smart_view_scopes_to_last_mutated_project(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let md1 = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Undoable MD".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        svc.create_task(
            "db",
            CreateDraft {
                title: "DB task".into(),
                ..Default::default()
            },
            test_today(),
        )
        .unwrap();

        let (view, handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 2
            })
        });

        vcx.update(|window, cx| view.focus_handle(cx).focus(window, cx));
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-z").unwrap());
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w
                .model()
                .transient_toast
                .as_deref()
                .map(str::to_string)),
            Some("No recently mutated project to undo.".to_string())
        );

        vcx.simulate_keystrokes("g 2");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("x");
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().last_mutated_project.as_deref() == Some("db")
            })
        });
        vcx.simulate_keystrokes("g a");
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-z").unwrap());
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w
                .model()
                .transient_toast
                .as_deref()
                .map(str::to_string)),
            Some("Undo is only supported for Markdown projects.".to_string())
        );

        vcx.simulate_keystrokes("g 1");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("x");
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().last_mutated_project.as_deref() == Some("md")
                    && w.model()
                        .project_snapshot("md")
                        .unwrap()
                        .tasks
                        .iter()
                        .find(|r| r.summary.uid == md1.created.uid)
                        .unwrap()
                        .is_terminal
            })
        });
        vcx.simulate_keystrokes("g a");
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-z").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                !w.model()
                    .project_snapshot("md")
                    .unwrap()
                    .tasks
                    .iter()
                    .find(|r| r.summary.uid == md1.created.uid)
                    .unwrap()
                    .is_terminal
            })
        });
    }

    #[test]
    fn nav_target_serialization_and_selected_child_index() {
        for (raw, expected) in [
            ("smart:active", NavTarget::Smart(SmartView::Active)),
            ("smart:eligible", NavTarget::Smart(SmartView::Eligible)),
            ("smart:overdue", NavTarget::Smart(SmartView::Overdue)),
            ("smart:all", NavTarget::Smart(SmartView::All)),
            ("project:work", NavTarget::Project("work".into())),
        ] {
            assert_eq!(parse_nav_target(raw), Some(expected.clone()));
            assert_eq!(format_nav_target(&expected), raw);
        }
        assert_eq!(parse_nav_target("project:"), None);
        assert_eq!(parse_nav_target("unknown:foo"), None);

        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let first = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "One".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let second = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Two".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        svc.move_task("md", &second.created.uid, "doing", test_today())
            .unwrap();
        let third = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Three".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        svc.move_task("md", &third.created.uid, "doing", test_today())
            .unwrap();

        let mut model = AppModel::new(home.clone(), ThemeMode::Dark);
        model.apply_workspace_snapshot(1, svc.load_workspace(test_today()));
        model.nav = NavTarget::Project("md".into());
        model.select(third.created.clone());
        assert_eq!(selected_child_index(&model), Some(4));

        model.toggle_group("project:md:todo");
        assert_eq!(selected_child_index(&model), Some(3));

        model.toggle_group("project:md:doing");
        assert_eq!(selected_child_index(&model), None);
        assert_eq!(first.created.key, TaskKey::new("MD", 1));
    }

    #[gpui::test]
    fn due_and_tag_pickers_keep_dialog_open_on_enter_and_cycle_due_presets_with_arrows(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let md1 = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Due and tag target".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let (view, handle, mut vcx) = open_test_window(home, cx);
        let window_id = handle.window_id();
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 1
            })
        });

        vcx.update(|window, cx| view.focus_handle(cx).focus(window, cx));
        vcx.simulate_keystrokes("g 1");
        vcx.run_until_parked();

        vcx.simulate_keystrokes("d");
        vcx.run_until_parked();
        assert!(vcx.read(|cx| {
            view.read(cx)
                .shortcuts()
                .registry
                .read(cx)
                .is_window_owned(window_id)
        }));

        vcx.simulate_input("not-a-date");
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("enter").unwrap());
        vcx.run_until_parked();
        assert!(vcx.read(|cx| {
            view.read(cx)
                .shortcuts()
                .registry
                .read(cx)
                .is_window_owned(window_id)
        }));

        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-a").unwrap());
        vcx.dispatch_keystroke(handle, Keystroke::parse("backspace").unwrap());
        vcx.dispatch_keystroke(handle, Keystroke::parse("down").unwrap());
        vcx.dispatch_keystroke(handle, Keystroke::parse("enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("md", &md1.created.uid)
                .map(|d| d.task.due.as_deref() == Some("2026-08-11"))
                .unwrap_or(false)
                && !vcx.read(|cx| {
                    view.read(cx)
                        .shortcuts()
                        .registry
                        .read(cx)
                        .is_window_owned(window_id)
                })
        });

        vcx.simulate_keystrokes("t");
        vcx.run_until_parked();
        assert!(vcx.read(|cx| {
            view.read(cx)
                .shortcuts()
                .registry
                .read(cx)
                .is_window_owned(window_id)
        }));

        vcx.simulate_input("bad,tag");
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("enter").unwrap());
        vcx.run_until_parked();
        assert!(vcx.read(|cx| {
            view.read(cx)
                .shortcuts()
                .registry
                .read(cx)
                .is_window_owned(window_id)
        }));

        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-a").unwrap());
        vcx.dispatch_keystroke(handle, Keystroke::parse("backspace").unwrap());
        vcx.simulate_input("urgent");
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("enter").unwrap());
        vcx.run_until_parked();
        assert!(vcx.read(|cx| {
            view.read(cx)
                .shortcuts()
                .registry
                .read(cx)
                .is_window_owned(window_id)
        }));

        vcx.dispatch_keystroke(handle, Keystroke::parse("enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("md", &md1.created.uid)
                .map(|d| d.task.tags == vec!["urgent".to_string()])
                .unwrap_or(false)
                && !vcx.read(|cx| {
                    view.read(cx)
                        .shortcuts()
                        .registry
                        .read(cx)
                        .is_window_owned(window_id)
                })
        });
    }

    #[gpui::test]
    fn delete_confirm_shows_reverse_dependency_refusal_inside_dialog(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let prereq = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Prerequisite".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let dependent = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Dependent".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        svc.add_dependency(
            "md",
            &dependent.created.uid,
            &prereq.created.uid,
            test_today(),
        )
        .unwrap();

        let (view, handle, mut vcx) = open_test_window(home, cx);
        let window_id = handle.window_id();
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 2
            })
        });

        vcx.update(|window, cx| view.focus_handle(cx).focus(window, cx));
        vcx.simulate_keystrokes("g 1");
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().selected_task().unwrap().uid.clone()),
            prereq.created.uid
        );

        vcx.dispatch_keystroke(handle, Keystroke::parse("shift-cmd-backspace").unwrap());
        vcx.run_until_parked();
        assert!(vcx.read(|cx| {
            view.read(cx)
                .shortcuts()
                .registry
                .read(cx)
                .is_window_owned(window_id)
        }));

        vcx.dispatch_keystroke(handle, Keystroke::parse("enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, cx| {
                w.active_delete_dialog
                    .as_ref()
                    .and_then(|(_, dlg)| dlg.upgrade())
                    .and_then(|dlg| dlg.read(cx).error().map(|e| e.contains("depends on it")))
                    .unwrap_or(false)
            })
        });
        assert!(vcx.read(|cx| {
            view.read(cx)
                .shortcuts()
                .registry
                .read(cx)
                .is_window_owned(window_id)
        }));
        assert!(svc.load_task_detail("md", &prereq.created.uid).is_ok());

        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        assert!(!vcx.read(|cx| {
            view.read(cx)
                .shortcuts()
                .registry
                .read(cx)
                .is_window_owned(window_id)
        }));
    }

    #[gpui::test]
    fn coalesced_refreshes_do_not_leak_active_requests_and_detail_triage_updates_active_detail(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let md1 = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Detail triage".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().workspace_loaded && w.active_requests == 0
            })
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.request_refresh_workspace(cx);
                w.request_refresh_workspace(cx);
                w.request_refresh_workspace(cx);
                w.request_refresh_project("md", cx);
                w.request_refresh_project("md", cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.active_requests == 0)
        });

        vcx.update(|window, cx| view.focus_handle(cx).focus(window, cx));
        vcx.simulate_keystrokes("g 1 enter");
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .active_detail
                    .as_ref()
                    .is_some_and(|d| d.task.uid.as_str() == md1.created.uid)
            })
        });
        let initial_rev = view.read_with(&vcx, |w, _| {
            w.model().active_detail.as_ref().unwrap().revision.clone()
        });

        vcx.simulate_keystrokes("p");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("k enter");
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .active_detail
                    .as_ref()
                    .is_some_and(|d| d.task.priority == Priority::High && d.revision != initial_rev)
            })
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, _| {
                w.model.snapshot.projects[0].earliest_pending_since_ms = Some(1_000);
                let now = 100_000;
                assert_eq!(w.next_grace_deadline(now), Some(now + 5_000));
                assert_eq!(w.next_grace_deadline(now + 1_000), Some(now + 5_000));
                assert_eq!(w.next_grace_deadline(now + 5_000), Some(now + 15_000));
            });
        });
    }

    fn seed_rich_markdown_project() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("cadet");
        let md_dir = dir.path().join("rich");
        std::fs::create_dir_all(&md_dir).unwrap();
        let src = r#"[project]
id = "rich"
name = "Rich Project"
prefix = "RICH"

[tasks]
match = "frontmatter"

[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]

[[fields]]
name = "stage"
type = "enum"
values = ["alpha", "beta", "gamma"]

[[fields]]
name = "points"
type = "int"

[[fields]]
name = "shipped"
type = "bool"

[[fields]]
name = "starts_at"
type = "datetime"

[[fields]]
name = "labels"
type = "list<string>"
"#;
        std::fs::write(md_dir.join("project.toml"), src).unwrap();
        let mut reg = Registry::load_from(home.clone()).unwrap();
        reg.upsert_project(Project {
            id: "rich".into(),
            path: Some(md_dir.clone()),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.set_default("rich").unwrap();
        reg.save().unwrap();
        (dir, home, md_dir)
    }

    #[gpui::test]
    fn preferences_redraw_preserves_detail_keyboard_focus(cx: &mut TestAppContext) {
        let (_dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let task = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Original".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let (view, handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 1
            })
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.push_detail(task.created.clone(), window, cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| w.detail_editor().is_some())
        });
        view.update(&mut vcx, |w, cx| w.open_source_settings(None, cx));
        vcx.run_until_parked();
        let preferences = view.read_with(&vcx, |w, _| {
            w.settings_controller().slot().handle().unwrap()
        });
        vcx.update(|window, cx| {
            let title = view.read(cx).detail_editor().unwrap().title_input.clone();
            title.update(cx, |input, cx| input.focus(window, cx));
        });
        vcx.simulate_keystrokes("cmd-a backspace");
        vcx.simulate_input("Revised");
        vcx.run_until_parked();
        preferences
            .update(&mut vcx, |_, window, cx| {
                window.refresh();
                let _ = window.draw(cx);
            })
            .unwrap();
        vcx.dispatch_keystroke(handle, Keystroke::parse("enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            svc.load_task_detail("md", &task.created.uid)
                .is_ok_and(|detail| detail.task.title == "Revised")
                && view.read_with(cx, |w, _| !w.detail_has_unsaved_edits())
        });
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().route.clone()),
            Route::Detail(task.created.clone())
        );
        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().route.clone()),
            Route::List
        );
    }

    #[gpui::test]
    fn detail_view_enter_esc_arbitration_preserves_selection(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let first = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Detail Alpha".into(),
                    body: "# Heading\n\nInitial markdown body.".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let second = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Detail Beta".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let (view, handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 2
            })
        });

        vcx.update(|window, cx| view.focus_handle(cx).focus(window, cx));
        vcx.simulate_keystrokes("g 1 j");
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().selected_task().unwrap().uid.clone()),
            second.created.uid
        );

        vcx.simulate_keystrokes("enter");
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor()
                    .is_some_and(|e| e.detail.task.uid.as_str() == second.created.uid)
            })
        });
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().route.clone()),
            Route::Detail(second.created.clone())
        );

        vcx.simulate_keystrokes("e");
        vcx.run_until_parked();
        assert!(view.read_with(&vcx, |w, _| w.detail_editor().unwrap().body_editing()));

        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        assert!(!view.read_with(&vcx, |w, _| w.detail_editor().unwrap().body_editing()));
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().route.clone()),
            Route::Detail(second.created.clone())
        );

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let title = w.detail_editor().unwrap().title_input.clone();
                title.update(cx, |input, cx| input.focus(window, cx));
            });
        });
        vcx.run_until_parked();
        assert!(vcx.update(|window, cx| {
            view.read(cx)
                .detail_editor()
                .unwrap()
                .has_focused_input(window, cx)
        }));
        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().route.clone()),
            Route::Detail(second.created.clone())
        );

        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().route.clone()),
            Route::List
        );
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().selected_task().unwrap().uid.clone()),
            second.created.uid
        );

        assert_eq!(first.created.key, TaskKey::new("MD", 1));
    }

    #[gpui::test]
    fn detail_view_edits_fields_body_title_and_prereqs_preserving_frontmatter(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _md_dir) = seed_rich_markdown_project();
        let svc = CadetService::new(home.clone());
        let prereq = svc
            .create_task(
                "rich",
                CreateDraft {
                    title: "Prerequisite".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let target = svc
            .create_task(
                "rich",
                CreateDraft {
                    title: "Original Title".into(),
                    body: "Original body".into(),
                    due: Some("2026-08-12".into()),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let md_path = PathBuf::from(
            svc.load_task_detail("rich", &target.created.uid)
                .unwrap()
                .file_path
                .unwrap(),
        );
        let raw = std::fs::read_to_string(&md_path).unwrap();
        let patched = raw.replace(
            "due: 2026-08-12",
            "due: 2026-8-12\n# keep comment\nauthor: Ada",
        );
        assert_ne!(raw, patched);
        std::fs::write(&md_path, patched).unwrap();

        let (view, handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 2
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(target.created.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor()
                    .is_some_and(|e| e.detail.task.uid.as_str() == target.created.uid)
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let title = w.detail_editor().unwrap().title_input.clone();
                title.update(cx, |input, cx| {
                    input.focus(window, cx);
                    input.set_value("Renamed Title", window, cx);
                });
                w.commit_detail_title(window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            std::fs::read_to_string(&md_path)
                .unwrap()
                .contains("title: \"Renamed Title\"")
                && view.read_with(vcx, |w, _| {
                    w.detail_editor()
                        .is_some_and(|e| e.detail.task.title == "Renamed Title" && !e.title_dirty)
                })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.set_detail_body_editing(true, window, cx);
                let body = w.detail_editor().unwrap().body_textarea.clone();
                body.update(cx, |area, cx| {
                    area.set_value("Updated **body**", window, cx)
                });
                w.commit_detail_body(true, window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            std::fs::read_to_string(&md_path)
                .unwrap()
                .contains("Updated **body**")
                && view.read_with(vcx, |w, _| !w.detail_editor().unwrap().body_editing())
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.open_detail_enum_picker("stage", window, cx);
            });
        });
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("down").unwrap());
        vcx.dispatch_keystroke(handle, Keystroke::parse("enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("rich", &target.created.uid)
                .unwrap()
                .task
                .fields
                .get("stage")
                == Some(&FieldValue::Str("beta".into()))
                && view.read_with(vcx, |w, _| {
                    w.detail_editor().unwrap().detail.task.fields.get("stage")
                        == Some(&FieldValue::Str("beta".into()))
                })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                if let Some(CustomFieldEditor::Input { input, .. }) =
                    w.detail_editor().unwrap().custom_fields.get("points")
                {
                    let input = input.clone();
                    input.update(cx, |s, cx| s.set_value("8", window, cx));
                }
                w.commit_detail_custom_field("points", window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("rich", &target.created.uid)
                .unwrap()
                .task
                .fields
                .get("points")
                == Some(&FieldValue::Int(8))
                && view.read_with(vcx, |w, _| {
                    w.detail_editor().unwrap().detail.task.fields.get("points")
                        == Some(&FieldValue::Int(8))
                })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.set_detail_bool_field("shipped", true, window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("rich", &target.created.uid)
                .unwrap()
                .task
                .fields
                .get("shipped")
                == Some(&FieldValue::Bool(true))
                && view.read_with(vcx, |w, _| {
                    w.detail_editor().unwrap().detail.task.fields.get("shipped")
                        == Some(&FieldValue::Bool(true))
                })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                if let Some(CustomFieldEditor::Input { input, .. }) =
                    w.detail_editor().unwrap().custom_fields.get("starts_at")
                {
                    let input = input.clone();
                    input.update(cx, |s, cx| s.set_value("2026-08-10", window, cx));
                }
                w.commit_detail_custom_field("starts_at", window, cx);
            });
        });
        vcx.run_until_parked();
        assert!(view.read_with(&vcx, |w, _| {
            w.detail_editor()
                .unwrap()
                .custom_fields
                .get("starts_at")
                .unwrap()
                .error()
                .is_some_and(|e| e.contains("RFC 3339"))
        }));

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                if let Some(CustomFieldEditor::Input { input, .. }) =
                    w.detail_editor().unwrap().custom_fields.get("starts_at")
                {
                    let input = input.clone();
                    input.update(cx, |s, cx| {
                        s.set_value("2026-08-10T14:30:00Z", window, cx);
                    });
                }
                w.commit_detail_custom_field("starts_at", window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("rich", &target.created.uid)
                .unwrap()
                .task
                .fields
                .get("starts_at")
                == Some(&FieldValue::Date("2026-08-10T14:30:00Z".into()))
                && view.read_with(vcx, |w, _| {
                    w.detail_editor()
                        .unwrap()
                        .detail
                        .task
                        .fields
                        .get("starts_at")
                        == Some(&FieldValue::Date("2026-08-10T14:30:00Z".into()))
                })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                if let Some(CustomFieldEditor::List { input, .. }) =
                    w.detail_editor().unwrap().custom_fields.get("labels")
                {
                    let input = input.clone();
                    input.update(cx, |s, cx| s.set_value("ui, core", window, cx));
                }
                w.commit_detail_list_field_input("labels", window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("rich", &target.created.uid)
                .unwrap()
                .task
                .fields
                .get("labels")
                == Some(&FieldValue::List(vec!["ui".into(), "core".into()]))
                && view.read_with(vcx, |w, _| {
                    w.detail_editor().unwrap().detail.task.fields.get("labels")
                        == Some(&FieldValue::List(vec!["ui".into(), "core".into()]))
                })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.open_add_prerequisite_picker(window, cx);
            });
        });
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor()
                    .unwrap()
                    .detail
                    .dependencies
                    .iter()
                    .any(|d| d.uid == prereq.created.uid)
            })
        });

        let final_raw = std::fs::read_to_string(&md_path).unwrap();
        assert!(final_raw.contains("due: 2026-8-12"), "{final_raw}");
        assert!(final_raw.contains("# keep comment"), "{final_raw}");
        assert!(final_raw.contains("author: Ada"), "{final_raw}");

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.navigate_to_prerequisite(prereq.created.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor()
                    .is_some_and(|e| e.detail.task.uid.as_str() == prereq.created.uid)
            })
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(target.created.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor()
                    .is_some_and(|e| e.detail.task.uid.as_str() == target.created.uid)
            })
        });
        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.request_remove_prerequisite(prereq.created.uid.clone(), cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().unwrap().detail.dependencies.is_empty()
            })
        });
    }

    #[gpui::test]
    fn detail_view_conflict_banner_on_external_edit_reload_and_keep_mine(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let task = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Initial".into(),
                    body: "Disk v1".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let md_path = PathBuf::from(
            svc.load_task_detail("md", &task.created.uid)
                .unwrap()
                .file_path
                .unwrap(),
        );

        let (view, _handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 1
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(task.created.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.detail_editor().is_some())
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.set_detail_body_editing(true, window, cx);
                let body = w.detail_editor().unwrap().body_textarea.clone();
                body.update(cx, |area, cx| area.focus(window, cx));
            });
        });
        vcx.simulate_input("My draft");
        vcx.run_until_parked();
        assert!(view.read_with(&vcx, |w, _| w.detail_has_unsaved_edits()));

        let v2 = std::fs::read_to_string(&md_path)
            .unwrap()
            .replace("Disk v1", "Disk v2");
        std::fs::write(&md_path, v2).unwrap();

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.commit_detail_body(true, window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor()
                    .unwrap()
                    .conflict
                    .as_ref()
                    .is_some_and(|c| c.latest_detail.is_some())
            })
        });
        assert!(
            std::fs::read_to_string(&md_path)
                .unwrap()
                .contains("Disk v2")
        );

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.keep_mine_detail_edits(window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            std::fs::read_to_string(&md_path)
                .unwrap()
                .contains("My draft")
                && view.read_with(vcx, |w, _| w.detail_editor().unwrap().conflict.is_none())
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.set_detail_body_editing(true, window, cx);
                let body = w.detail_editor().unwrap().body_textarea.clone();
                body.update(cx, |area, cx| area.focus(window, cx));
            });
        });
        vcx.simulate_input("Second draft ");
        vcx.run_until_parked();
        let v3 = std::fs::read_to_string(&md_path)
            .unwrap()
            .replace("My draft", "Disk v3");
        std::fs::write(&md_path, v3).unwrap();
        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.request_refresh_project("md", cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor()
                    .unwrap()
                    .conflict
                    .as_ref()
                    .is_some_and(|c| c.latest_detail.is_some())
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.reload_detail_from_disk(window, cx);
            });
        });
        vcx.run_until_parked();
        assert!(view.read_with(&vcx, |w, cx| {
            let editor = w.detail_editor().unwrap();
            editor.conflict.is_none()
                && !editor.is_dirty()
                && editor.body_textarea.read(cx).value().contains("Disk v3")
        }));
    }

    #[gpui::test]
    fn detail_view_guards_cmd_z_when_dirty_and_reverts_clean_immediately(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let task = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Before Edit".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let md_path = PathBuf::from(
            svc.load_task_detail("md", &task.created.uid)
                .unwrap()
                .file_path
                .unwrap(),
        );

        let (view, handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 1
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(task.created.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.detail_editor().is_some())
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let title = w.detail_editor().unwrap().title_input.clone();
                title.update(cx, |input, cx| {
                    input.focus(window, cx);
                    input.set_value("Committed Edit", window, cx);
                });
                w.commit_detail_title(window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            std::fs::read_to_string(&md_path)
                .unwrap()
                .contains("title: \"Committed Edit\"")
                && view.read_with(vcx, |w, _| {
                    w.detail_editor()
                        .is_some_and(|e| e.detail.task.title == "Committed Edit" && !e.title_dirty)
                })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.set_detail_body_editing(true, window, cx);
                let body = w.detail_editor().unwrap().body_textarea.clone();
                body.update(cx, |area, cx| area.focus(window, cx));
            });
        });
        vcx.simulate_input("Unsaved text");
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        assert!(view.read_with(&vcx, |w, _| w.detail_has_unsaved_edits()));

        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-z").unwrap());
        vcx.run_until_parked();
        assert!(
            std::fs::read_to_string(&md_path)
                .unwrap()
                .contains("title: \"Committed Edit\"")
        );
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().transient_toast.clone()),
            Some("Save or discard unsaved edits before undoing.".into())
        );

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.discard_detail_body(window, cx);
            });
        });
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-z").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            std::fs::read_to_string(&md_path)
                .unwrap()
                .contains("title: \"Before Edit\"")
                && view.read_with(vcx, |w, _| {
                    w.detail_editor()
                        .is_some_and(|e| e.detail.task.title == "Before Edit")
                })
        });
    }

    #[gpui::test]
    fn a_task_that_leaves_off_screen_scrolls_to_the_next_one(cx: &mut TestAppContext) {
        for keys in ["x", "shift-cmd-backspace enter"] {
            let (view, mut vcx, _dir) = long_list(cx);
            let scroll = scroll_to_bottom(&view, &mut vcx);

            for key in keys.split(' ') {
                vcx.simulate_keystrokes(key);
                vcx.run_until_parked();
            }
            wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
                view.read_with(vcx, |w, _| w.active_requests() == 0)
            });

            assert!(scroll.offset().y > px(-100.), "{keys}");
        }
    }

    #[gpui::test]
    fn a_refresh_that_overtakes_the_answer_scrolls_to_the_next_one_too(cx: &mut TestAppContext) {
        let (view, mut vcx, _dir) = long_list(cx);
        let scroll = scroll_to_bottom(&view, &mut vcx);

        view.update(&mut vcx, |w, cx| {
            let task = w.model.selected_task().cloned().unwrap();
            let project_id = task.project_id.clone();
            w.request_complete_task(task, cx);
            w.request_refresh_project(&project_id, cx);
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.active_requests() == 0)
        });

        assert!(scroll.offset().y > px(-100.));
    }

    #[gpui::test]
    fn ticking_a_row_far_from_the_selected_one_does_not_scroll(cx: &mut TestAppContext) {
        let (view, mut vcx, _dir) = long_list(cx);
        let scroll = scroll_to_bottom(&view, &mut vcx);
        let before = scroll.offset().y;

        view.update(&mut vcx, |w, cx| {
            let rows = w.model.flat_visible_tasks();
            let last = AppModel::task_ref(rows.last().unwrap());
            w.request_complete_task(last, cx);
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.active_requests() == 0)
        });

        assert!(scroll.offset().y < before + px(100.));
    }

    #[gpui::test]
    fn a_page_that_is_gone_leaves_the_selection_of_the_list_alone(cx: &mut TestAppContext) {
        let (view, mut vcx, _dir) = long_list(cx);
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let rows = w.model.flat_visible_tasks();
                let opened = AppModel::task_ref(rows.last().unwrap());
                let selected = w.model.selected_task().cloned().unwrap();
                w.push_detail(opened.clone(), window, cx);

                w.model.pop_gone_detail();

                assert_eq!(w.model.selected_task(), Some(&selected));
                assert_eq!(w.model.unconfirmed_since(), Some(&opened.key));
            });
        });
    }

    // 80 tasks with the first one selected.
    fn long_list(
        cx: &mut TestAppContext,
    ) -> (Entity<CadetWindow>, VisualTestContext, tempfile::TempDir) {
        let (dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        for n in 1..=80 {
            let draft = CreateDraft {
                title: format!("task {n}"),
                ..Default::default()
            };
            svc.create_task("db", draft, test_today()).unwrap();
        }
        let (view, _, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 80
            })
        });
        vcx.update(|window, cx| view.focus_handle(cx).focus(window, cx));
        (view, vcx, dir)
    }

    fn scroll_to_bottom(view: &Entity<CadetWindow>, vcx: &mut VisualTestContext) -> ScrollHandle {
        let scroll = view.read_with(vcx, |w, _| w.list_scroll_handle.clone());
        scroll.scroll_to_bottom();
        vcx.update(|window, _| window.refresh());
        vcx.run_until_parked();
        assert!(scroll.offset().y < px(-1000.));
        scroll
    }

    #[gpui::test]
    fn detail_pickers_target_detail_task_after_terminal_transition(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let first = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "First Active".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let second = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Second Active".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let (view, handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 2
            })
        });

        vcx.update(|window, cx| view.focus_handle(cx).focus(window, cx));
        vcx.simulate_keystrokes("enter");
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor()
                    .is_some_and(|e| e.detail.task.uid.as_str() == first.created.uid)
            })
        });

        vcx.simulate_keystrokes("s");
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("down").unwrap());
        vcx.dispatch_keystroke(handle, Keystroke::parse("down").unwrap());
        vcx.dispatch_keystroke(handle, Keystroke::parse("enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("md", &first.created.uid)
                .is_ok_and(|d| d.task.state == "done")
                && view.read_with(vcx, |w, _| {
                    w.detail_editor()
                        .is_some_and(|e| e.detail.task.state == "done")
                        && w.model().selected_task().map(|r| r.uid.as_str())
                            == Some(second.created.uid.as_str())
                })
        });

        vcx.simulate_keystrokes("p");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("k enter");
        wait_until(&mut vcx, Duration::from_secs(5), |_vcx| {
            svc.load_task_detail("md", &first.created.uid)
                .is_ok_and(|d| d.task.priority == Priority::High)
        });
        assert_eq!(
            svc.load_task_detail("md", &second.created.uid)
                .unwrap()
                .task
                .priority,
            Priority::Normal
        );

        vcx.simulate_keystrokes("d");
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("down").unwrap());
        vcx.dispatch_keystroke(handle, Keystroke::parse("enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |_vcx| {
            svc.load_task_detail("md", &first.created.uid)
                .is_ok_and(|d| d.task.due.as_deref() == Some("2026-08-11"))
        });
        assert_eq!(
            svc.load_task_detail("md", &second.created.uid)
                .unwrap()
                .task
                .due,
            None
        );

        vcx.simulate_keystrokes("t");
        vcx.run_until_parked();
        vcx.simulate_input("focus");
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("enter").unwrap());
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |_vcx| {
            svc.load_task_detail("md", &first.created.uid)
                .is_ok_and(|d| d.task.tags == vec!["focus".to_string()])
        });
        assert!(
            svc.load_task_detail("md", &second.created.uid)
                .unwrap()
                .task
                .tags
                .is_empty()
        );
    }

    #[gpui::test]
    fn detail_clear_bool_enum_list_missing_prereq_cmd_enter_and_noop_skip(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir) = seed_rich_markdown_project();
        let svc = CadetService::new(home.clone());
        let mut fields = std::collections::BTreeMap::new();
        fields.insert("stage".into(), FieldValue::Str("alpha".into()));
        fields.insert("shipped".into(), FieldValue::Bool(true));
        fields.insert(
            "labels".into(),
            FieldValue::List(vec!["ui".into(), "core".into()]),
        );
        let target = svc
            .create_task(
                "rich",
                CreateDraft {
                    title: "Rich Clear Test".into(),
                    body: "Initial body".into(),
                    fields,
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let md_path = PathBuf::from(
            svc.load_task_detail("rich", &target.created.uid)
                .unwrap()
                .file_path
                .unwrap(),
        );
        let missing_uid = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let raw = std::fs::read_to_string(&md_path).unwrap();
        let patched = raw.replacen(
            "\n---\n",
            &format!("\ndepends_on: [{missing_uid}]\n---\n"),
            1,
        );
        assert_ne!(raw, patched);
        std::fs::write(&md_path, patched).unwrap();

        let (view, handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 1
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(target.created.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().is_some_and(|e| {
                    e.detail
                        .dependencies
                        .iter()
                        .any(|d| d.uid == missing_uid && d.reason == Some("missing"))
                })
            })
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.request_remove_prerequisite(missing_uid.into(), cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().unwrap().detail.dependencies.is_empty()
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.set_detail_body_editing(true, window, cx);
                let area = w.detail_editor().unwrap().body_textarea.clone();
                area.update(cx, |s, cx| s.set_value("Saved via cmd-enter", window, cx));
            });
        });
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("rich", &target.created.uid)
                .is_ok_and(|d| d.task.body == "Saved via cmd-enter")
                && view.read_with(vcx, |w, _| !w.detail_editor().unwrap().body_editing())
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                if let Some(CustomFieldEditor::List { input, .. }) =
                    w.detail_editor().unwrap().custom_fields.get("labels")
                {
                    let input = input.clone();
                    input.update(cx, |s, cx| s.focus(window, cx));
                }
            });
        });
        vcx.simulate_input("ops");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.remove_detail_list_item("labels", "ui", window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |_vcx| {
            svc.load_task_detail("rich", &target.created.uid)
                .is_ok_and(|d| {
                    d.task.fields.get("labels") == Some(&FieldValue::List(vec!["core".into()]))
                })
        });
        assert!(view.read_with(&vcx, |w, cx| {
            match w.detail_editor().unwrap().custom_fields.get("labels") {
                Some(CustomFieldEditor::List {
                    items,
                    input,
                    input_dirty,
                    ..
                }) => {
                    items == &vec!["core".to_string()]
                        && input.read(cx).value() == "ops"
                        && *input_dirty
                }
                _ => false,
            }
        }));

        for field in ["shipped", "stage", "labels"] {
            vcx.update(|window, cx| {
                view.update(cx, |w, cx| {
                    w.clear_detail_custom_field(field, window, cx);
                });
            });
            wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
                svc.load_task_detail("rich", &target.created.uid)
                    .is_ok_and(|d| !d.task.fields.contains_key(field))
                    && view.read_with(vcx, |w, _| {
                        let editor = w.detail_editor().unwrap();
                        !editor.detail.task.fields.contains_key(field)
                            && !editor.custom_fields.get(field).unwrap().is_dirty()
                    })
            });
        }

        let rev_before_noop = view.read_with(&vcx, |w, _| {
            w.detail_editor().unwrap().base_revision.clone()
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.clear_detail_custom_field("points", window, cx);
                w.commit_detail_custom_field("points", window, cx);
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w
                .detail_editor()
                .unwrap()
                .base_revision
                .clone()),
            rev_before_noop
        );
    }

    #[gpui::test]
    fn detail_keep_mine_preserves_bool_enum_clear_list_and_reverted_base_revision(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _md_dir) = seed_rich_markdown_project();
        let svc = CadetService::new(home.clone());
        let mut fields = std::collections::BTreeMap::new();
        fields.insert("stage".into(), FieldValue::Str("alpha".into()));
        fields.insert("shipped".into(), FieldValue::Bool(false));
        fields.insert("points".into(), FieldValue::Int(5));
        fields.insert(
            "labels".into(),
            FieldValue::List(vec!["ui".into(), "core".into()]),
        );
        let task = svc
            .create_task(
                "rich",
                CreateDraft {
                    title: "Conflict Fields".into(),
                    body: "Disk v1".into(),
                    fields,
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let md_path = PathBuf::from(
            svc.load_task_detail("rich", &task.created.uid)
                .unwrap()
                .file_path
                .unwrap(),
        );

        let (view, handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 1
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(task.created.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.detail_editor().is_some())
        });

        let bump_disk = |marker: &str| {
            let content = std::fs::read_to_string(&md_path).unwrap();
            let updated = if content.contains("Disk v1") {
                content.replace("Disk v1", marker)
            } else {
                format!("{content}\n{marker}")
            };
            std::fs::write(&md_path, updated).unwrap();
        };

        bump_disk("Disk v2");
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.set_detail_bool_field("shipped", true, window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor()
                    .unwrap()
                    .conflict
                    .as_ref()
                    .is_some_and(|c| c.latest_detail.is_some())
            })
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.keep_mine_detail_edits(window, cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("rich", &task.created.uid)
                .is_ok_and(|d| d.task.fields.get("shipped") == Some(&FieldValue::Bool(true)))
                && view.read_with(vcx, |w, _| w.detail_editor().unwrap().conflict.is_none())
        });

        bump_disk("Disk v3");
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.open_detail_enum_picker("stage", window, cx);
            });
        });
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("down").unwrap());
        vcx.dispatch_keystroke(handle, Keystroke::parse("enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor()
                    .unwrap()
                    .conflict
                    .as_ref()
                    .is_some_and(|c| c.latest_detail.is_some())
            })
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.keep_mine_detail_edits(window, cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("rich", &task.created.uid)
                .is_ok_and(|d| d.task.fields.get("stage") == Some(&FieldValue::Str("beta".into())))
                && view.read_with(vcx, |w, _| w.detail_editor().unwrap().conflict.is_none())
        });

        bump_disk("Disk v4");
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.clear_detail_custom_field("points", window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor()
                    .unwrap()
                    .conflict
                    .as_ref()
                    .is_some_and(|c| c.latest_detail.is_some())
            })
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.keep_mine_detail_edits(window, cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("rich", &task.created.uid)
                .is_ok_and(|d| !d.task.fields.contains_key("points"))
                && view.read_with(vcx, |w, _| w.detail_editor().unwrap().conflict.is_none())
        });

        bump_disk("Disk v5");
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.remove_detail_list_item("labels", "ui", window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor()
                    .unwrap()
                    .conflict
                    .as_ref()
                    .is_some_and(|c| c.latest_detail.is_some())
            })
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.keep_mine_detail_edits(window, cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("rich", &task.created.uid)
                .is_ok_and(|d| {
                    d.task.fields.get("labels") == Some(&FieldValue::List(vec!["core".into()]))
                })
                && view.read_with(vcx, |w, _| w.detail_editor().unwrap().conflict.is_none())
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let title = w.detail_editor().unwrap().title_input.clone();
                title.update(cx, |s, cx| s.focus(window, cx));
            });
        });
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-a").unwrap());
        vcx.dispatch_keystroke(handle, Keystroke::parse("backspace").unwrap());
        vcx.simulate_input("No Loop Title");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.detail_editor_mut().unwrap().conflict = Some(ExternalConflict {
                    latest_detail: None,
                });
                w.keep_mine_detail_edits(window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("rich", &task.created.uid)
                .is_ok_and(|d| d.task.title == "No Loop Title")
                && view.read_with(vcx, |w, _| {
                    let editor = w.detail_editor().unwrap();
                    editor.conflict.is_none() && !editor.is_dirty()
                })
        });
    }

    #[gpui::test]
    fn detail_guards_unsaved_navigation_and_serializes_concurrent_saves(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir) = seed_rich_markdown_project();
        let svc = CadetService::new(home.clone());
        let first = svc
            .create_task(
                "rich",
                CreateDraft {
                    title: "First Task".into(),
                    body: "Non-empty body".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let second = svc
            .create_task(
                "rich",
                CreateDraft {
                    title: "Second Task".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let (view, handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().smart_view_count(SmartView::Active) == 2
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(first.created.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.detail_editor().is_some())
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let title = w.detail_editor().unwrap().title_input.clone();
                title.update(cx, |s, cx| s.focus(window, cx));
            });
        });
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-a").unwrap());
        vcx.dispatch_keystroke(handle, Keystroke::parse("backspace").unwrap());
        vcx.simulate_input("Unsaved Title");
        vcx.run_until_parked();
        assert!(view.read_with(&vcx, |w, _| w.detail_has_unsaved_edits()));

        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().route.clone()),
            Route::Detail(first.created.clone())
        );

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.select_nav(NavTarget::Smart(SmartView::All), window, cx);
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().route.clone()),
            Route::Detail(first.created.clone())
        );
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().transient_toast.clone()),
            Some("Save or discard unsaved edits before leaving.".into())
        );

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(second.created.clone(), window, cx);
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().route.clone()),
            Route::Detail(first.created.clone())
        );

        vcx.simulate_keystrokes("/");
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().route.clone()),
            Route::Detail(first.created.clone())
        );

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.set_detail_bool_field("shipped", true, window, cx);
                w.commit_detail_title(window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            svc.load_task_detail("rich", &first.created.uid)
                .is_ok_and(|d| {
                    d.task.title == "Unsaved Title"
                        && d.task.fields.get("shipped") == Some(&FieldValue::Bool(true))
                })
                && view.read_with(vcx, |w, _| {
                    let editor = w.detail_editor().unwrap();
                    editor.conflict.is_none() && !editor.is_dirty()
                })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.set_detail_body_editing(true, window, cx);
                let area = w.detail_editor().unwrap().body_textarea.clone();
                area.update(cx, |s, cx| s.focus(window, cx));
            });
        });
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-a").unwrap());
        vcx.dispatch_keystroke(handle, Keystroke::parse("backspace").unwrap());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.set_detail_body_editing(false, window, cx);
            });
        });
        vcx.run_until_parked();
        assert!(view.read_with(&vcx, |w, cx| {
            let editor = w.detail_editor().unwrap();
            editor.body_dirty
                && !editor.body_editing()
                && editor.body_preview_text(cx).trim().is_empty()
        }));

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.discard_detail_body(window, cx));
        });
        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().route.clone()),
            Route::List
        );
    }

    #[gpui::test]
    fn quick_create_shortcut_owns_keyboard_and_submits_shorthand_with_default_due(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("cadet");
        let md_dir = dir.path().join("md");
        std::fs::create_dir_all(&md_dir).unwrap();
        std::fs::write(
            md_dir.join("project.toml"),
            "[project]\nid = \"md\"\nname = \"Markdown\"\nprefix = \"MD\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\n\
             [defaults]\ndue = \"+2d\"\n",
        )
        .unwrap();
        let mut reg = Registry::load_from(home.clone()).unwrap();
        reg.upsert_project(Project {
            id: "md".into(),
            path: Some(md_dir),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.set_default("md").unwrap();
        reg.save().unwrap();

        let svc = CadetService::new(home.clone());
        let first = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Existing task".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let (view, handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().workspace_loaded && w.model().selected_task().is_some()
            })
        });

        vcx.simulate_keystrokes("c");
        vcx.run_until_parked();
        let modal = view
            .read_with(&vcx, |w, _| w.quick_create_view())
            .expect("Quick Create modal should open on `c`");
        assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));

        vcx.update(|window, cx| {
            window.blur(cx);
        });
        vcx.simulate_keystrokes("x");
        vcx.run_until_parked();
        assert_eq!(
            svc.load_task_detail("md", &first.created.uid)
                .unwrap()
                .task
                .state,
            "todo"
        );

        vcx.update(|window, cx| {
            modal.update(cx, |m, cx| m.focus_title(window, cx));
        });
        vcx.simulate_input("[urgent] Ship desktop | Details here");
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());

        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.quick_create_view().is_none()
                    && w.model().transient_toast.as_deref() == Some("Created MD-2")
            })
        });

        let snap = svc.load_project("md", test_today()).unwrap();
        let created = snap
            .tasks
            .iter()
            .find(|r| r.summary.key == TaskKey::new("MD", 2))
            .unwrap();
        let detail = svc.load_task_detail("md", &created.summary.uid).unwrap();
        assert_eq!(detail.task.title, "Ship desktop");
        assert_eq!(detail.task.body, "Details here");
        assert_eq!(detail.task.tags, vec!["urgent"]);
        assert_eq!(detail.task.due.as_deref(), Some("2026-08-12"));

        vcx.simulate_keystrokes("c");
        vcx.run_until_parked();
        let modal2 = view.read_with(&vcx, |w, _| w.quick_create_view()).unwrap();
        vcx.update(|window, cx| {
            modal2.update(cx, |m, cx| {
                m.set_no_due(true, cx);
                m.focus_title(window, cx);
            });
        });
        vcx.simulate_input("No due task");
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());

        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.quick_create_view().is_none()
                    && w.model().transient_toast.as_deref() == Some("Created MD-3")
            })
        });
        let snap2 = svc.load_project("md", test_today()).unwrap();
        let no_due_row = snap2
            .tasks
            .iter()
            .find(|r| r.summary.key == TaskKey::new("MD", 3))
            .unwrap();
        assert_eq!(no_due_row.summary.due, None);

        vcx.simulate_keystrokes("c");
        vcx.run_until_parked();
        let modal3 = view.read_with(&vcx, |w, _| w.quick_create_view()).unwrap();
        vcx.update(|window, cx| {
            modal3.update(cx, |m, cx| m.focus_title(window, cx));
        });
        vcx.simulate_input("Fix arr[i] overflow");
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());

        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.quick_create_view().is_none()
                    && w.model().transient_toast.as_deref() == Some("Created MD-4")
            })
        });
        let snap3 = svc.load_project("md", test_today()).unwrap();
        let brackets_row = snap3
            .tasks
            .iter()
            .find(|r| r.summary.key == TaskKey::new("MD", 4))
            .unwrap();
        assert_eq!(brackets_row.summary.title, "Fix arr[i] overflow");
        let brackets_detail = svc
            .load_task_detail("md", &brackets_row.summary.uid)
            .unwrap();
        assert!(brackets_detail.task.tags.is_empty());
    }

    #[gpui::test]
    fn quick_create_required_custom_fields_block_until_valid(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("cadet");
        let md_dir = dir.path().join("req");
        std::fs::create_dir_all(&md_dir).unwrap();
        std::fs::write(
            md_dir.join("project.toml"),
            "[project]\nid = \"req\"\nname = \"Required\"\nprefix = \"RQ\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\n\
             [[fields]]\nname = \"owner\"\ntype = \"str\"\nrequired = true\n\n\
             [[fields]]\nname = \"points\"\ntype = \"int\"\nrequired = true\n\n\
             [[fields]]\nname = \"created_at\"\ntype = \"datetime\"\nrequired = true\n\n\
             [[fields]]\nname = \"approved\"\ntype = \"bool\"\nrequired = true\n\n\
             [[fields]]\nname = \"kind\"\ntype = \"enum\"\nvalues = [\"bug\", \"feat\"]\nrequired = true\n",
        )
        .unwrap();
        let mut reg = Registry::load_from(home.clone()).unwrap();
        reg.upsert_project(Project {
            id: "req".into(),
            path: Some(md_dir),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.set_default("req").unwrap();
        reg.save().unwrap();

        let (view, handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });

        vcx.simulate_keystrokes("c");
        vcx.run_until_parked();
        let modal = view.read_with(&vcx, |w, _| w.quick_create_view()).unwrap();
        assert_eq!(modal.read_with(&vcx, |m, _| m.required_field_count()), 5);

        vcx.simulate_input("With required fields");
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());
        vcx.run_until_parked();

        assert!(view.read_with(&vcx, |w, _| w.quick_create_view().is_some()));
        assert!(modal.read_with(&vcx, |m, _| m.form_error().is_some()));
        let svc = CadetService::new(home);
        assert!(
            svc.load_project("req", test_today())
                .unwrap()
                .tasks
                .is_empty()
        );

        vcx.update(|window, cx| {
            modal.update(cx, |m, cx| {
                m.required_field_input("owner")
                    .unwrap()
                    .update(cx, |s, cx| s.set_value("niels", window, cx));
                m.required_field_input("points")
                    .unwrap()
                    .update(cx, |s, cx| s.set_value("abc", window, cx));
                m.required_field_input("created_at")
                    .unwrap()
                    .update(cx, |s, cx| s.set_value("2026-08-10", window, cx));
                m.set_required_bool("approved", true, cx);
                m.set_required_enum("kind", "feat", cx);
                m.submit(window, cx);
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            modal.read_with(&vcx, |m, _| m
                .required_field_error("points")
                .map(str::to_string)),
            Some("Enter a whole number.".into())
        );
        assert_eq!(
            modal.read_with(&vcx, |m, _| m
                .required_field_error("created_at")
                .map(str::to_string)),
            Some("Use RFC 3339 timestamp, e.g. 2026-08-10T14:30:00Z.".into())
        );
        assert!(
            svc.load_project("req", test_today())
                .unwrap()
                .tasks
                .is_empty()
        );

        vcx.update(|window, cx| {
            modal.update(cx, |m, cx| {
                m.required_field_input("points")
                    .unwrap()
                    .update(cx, |s, cx| s.set_value("5", window, cx));
                m.required_field_input("created_at")
                    .unwrap()
                    .update(cx, |s, cx| s.set_value("2026-08-10T14:30:00Z", window, cx));
                m.submit(window, cx);
            });
        });

        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.quick_create_view().is_none()
                    && w.model().transient_toast.as_deref() == Some("Created RQ-1")
            })
        });
        let snap = svc.load_project("req", test_today()).unwrap();
        let created = &snap.tasks[0];
        let detail = svc.load_task_detail("req", &created.summary.uid).unwrap();
        assert_eq!(
            detail.task.fields.get("owner"),
            Some(&FieldValue::Str("niels".into()))
        );
        assert_eq!(detail.task.fields.get("points"), Some(&FieldValue::Int(5)));
        assert_eq!(
            detail.task.fields.get("created_at"),
            Some(&FieldValue::Date("2026-08-10T14:30:00Z".into()))
        );
        assert_eq!(
            detail.task.fields.get("approved"),
            Some(&FieldValue::Bool(true))
        );
        assert_eq!(
            detail.task.fields.get("kind"),
            Some(&FieldValue::Str("feat".into()))
        );
    }

    fn home_with_fields(dir: &std::path::Path, projects: &[(&str, &str)]) -> PathBuf {
        let home = dir.join("cadet");
        let mut reg = Registry::load_from(home.clone()).unwrap();
        for (id, fields) in projects {
            let store = dir.join(id);
            std::fs::create_dir_all(&store).unwrap();
            std::fs::write(
                store.join("project.toml"),
                format!(
                    "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{}\"\n\n\
                     [workflow]\nstates = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\n{fields}",
                    id.to_uppercase()
                ),
            )
            .unwrap();
            reg.upsert_project(Project {
                id: (*id).into(),
                path: Some(store),
                place: None,
                backend: BackendKind::Markdown,
                url: None,
                remote_project: None,
                token_env: None,
                source: None,
                dirs: vec![],
            });
        }
        reg.set_default(projects[0].0).unwrap();
        reg.save().unwrap();
        home
    }

    fn stored_fields(
        home: &std::path::Path,
        project: &str,
        title: &str,
    ) -> std::collections::BTreeMap<String, FieldValue> {
        let svc = CadetService::new(home.to_path_buf());
        let snap = svc.load_project(project, test_today()).unwrap();
        let row = snap
            .tasks
            .iter()
            .find(|t| t.summary.title == title)
            .unwrap();
        svc.load_task_detail(project, &row.summary.uid)
            .unwrap()
            .task
            .fields
    }

    #[gpui::test]
    fn quick_create_prefills_required_fields_from_their_defaults(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let home = home_with_fields(
            dir.path(),
            &[(
                "rq",
                "[[fields]]\nname = \"kind\"\ntype = \"enum\"\nvalues = [\"bug\", \"feat\"]\nrequired = true\ndefault = \"feat\"\n\n\
                 [[fields]]\nname = \"points\"\ntype = \"int\"\nrequired = true\ndefault = 2\n\n\
                 [[fields]]\nname = \"approved\"\ntype = \"bool\"\nrequired = true\ndefault = false\n\n\
                 [[fields]]\nname = \"areas\"\ntype = \"list<string>\"\nrequired = true\ndefault = [\"a, b\", \"c\"]\n\n\
                 [[fields]]\nname = \"origin\"\ntype = \"str\"\ndefault = \"app\"\n",
            )],
        );
        let (view, handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.simulate_keystrokes("c");
        vcx.run_until_parked();
        let modal = view.read_with(&vcx, |w, _| w.quick_create_view()).unwrap();
        assert!(!modal.read_with(&vcx, |m, cx| m.has_form_text(cx)));

        vcx.update(|_, cx| modal.update(cx, |m, cx| m.set_create_more(true, cx)));
        vcx.simulate_input("Plain");
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            modal.read_with(vcx, |m, _| m.status_notice() == Some("Created RQ-1"))
        });

        vcx.simulate_input("Changed");
        vcx.update(|window, cx| {
            modal.update(cx, |m, cx| {
                m.set_required_enum("kind", "bug", cx);
                m.required_field_input("points")
                    .unwrap()
                    .update(cx, |s, cx| s.set_value("5", window, cx));
            });
        });
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            modal.read_with(vcx, |m, _| m.status_notice() == Some("Created RQ-2"))
        });

        let expected = |kind: &str, points: i64| {
            std::collections::BTreeMap::from([
                ("approved".to_string(), FieldValue::Bool(false)),
                (
                    "areas".to_string(),
                    FieldValue::List(vec!["a, b".into(), "c".into()]),
                ),
                ("kind".to_string(), FieldValue::Str(kind.into())),
                ("origin".to_string(), FieldValue::Str("app".into())),
                ("points".to_string(), FieldValue::Int(points)),
            ])
        };
        assert_eq!(stored_fields(&home, "rq", "Plain"), expected("feat", 2));
        assert_eq!(stored_fields(&home, "rq", "Changed"), expected("bug", 5));
    }

    #[gpui::test]
    fn quick_create_stores_untouched_text_number_and_date_defaults_exactly(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let home = home_with_fields(
            dir.path(),
            &[(
                "rq",
                "[[fields]]\nname = \"label\"\ntype = \"string\"\nrequired = true\ndefault = \"a\\tb\"\n\n\
                 [[fields]]\nname = \"notes\"\ntype = \"text\"\nrequired = true\ndefault = \"one\\n\\ttwo\"\n\n\
                 [[fields]]\nname = \"ratio\"\ntype = \"float\"\nrequired = true\ndefault = 2\n\n\
                 [[fields]]\nname = \"day\"\ntype = \"date\"\nrequired = true\ndefault = 2026-08-10\n\n\
                 [[fields]]\nname = \"at\"\ntype = \"datetime\"\nrequired = true\ndefault = \"2026-08-10T14:30:00Z\"\n",
            )],
        );
        let (view, handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.simulate_keystrokes("c");
        vcx.run_until_parked();
        let modal = view.read_with(&vcx, |w, _| w.quick_create_view()).unwrap();
        assert!(!modal.read_with(&vcx, |m, cx| m.has_form_text(cx)));

        vcx.simulate_input("Plain");
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.quick_create_view().is_none())
        });

        assert_eq!(
            stored_fields(&home, "rq", "Plain"),
            std::collections::BTreeMap::from([
                (
                    "at".to_string(),
                    FieldValue::Date("2026-08-10T14:30:00Z".into())
                ),
                ("day".to_string(), FieldValue::Date("2026-08-10".into())),
                ("label".to_string(), FieldValue::Str("a\tb".into())),
                ("notes".to_string(), FieldValue::Str("one\n\ttwo".into())),
                ("ratio".to_string(), FieldValue::Float(2.0)),
            ])
        );
    }

    #[gpui::test]
    fn quick_create_refuses_a_cleared_default_of_a_required_field(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let home = home_with_fields(
            dir.path(),
            &[(
                "rq",
                "[[fields]]\nname = \"team\"\ntype = \"string\"\nrequired = true\ndefault = \"core\"\n",
            )],
        );
        let (view, _, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.simulate_keystrokes("c");
        vcx.run_until_parked();
        let modal = view.read_with(&vcx, |w, _| w.quick_create_view()).unwrap();

        vcx.simulate_input("Cleared");
        vcx.update(|window, cx| {
            modal.update(cx, |m, cx| {
                m.required_field_input("team")
                    .unwrap()
                    .update(cx, |s, cx| s.set_value("", window, cx));
                m.submit(window, cx);
            });
        });
        vcx.run_until_parked();

        assert_eq!(
            modal.read_with(&vcx, |m, _| m
                .required_field_error("team")
                .map(str::to_string)),
            Some("Required field.".into())
        );
    }

    #[gpui::test]
    fn quick_create_counts_a_changed_default_as_entered_text(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let home = home_with_fields(
            dir.path(),
            &[(
                "rq",
                "[[fields]]\nname = \"team\"\ntype = \"string\"\nrequired = true\ndefault = \"core\"\n",
            )],
        );
        let (view, _, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.simulate_keystrokes("c");
        vcx.run_until_parked();
        let modal = view.read_with(&vcx, |w, _| w.quick_create_view()).unwrap();

        vcx.update(|window, cx| {
            modal
                .read(cx)
                .required_field_input("team")
                .unwrap()
                .clone()
                .update(cx, |s, cx| s.set_value("web", window, cx));
        });

        assert!(modal.read_with(&vcx, |m, cx| m.has_form_text(cx)));
    }

    #[gpui::test]
    fn quick_create_shows_the_default_of_the_project_it_is_switched_to(cx: &mut TestAppContext) {
        let team = |default: &str| {
            format!(
                "[[fields]]\nname = \"team\"\ntype = \"string\"\nrequired = true\ndefault = \"{default}\"\n"
            )
        };
        let dir = tempfile::tempdir().unwrap();
        let home = home_with_fields(dir.path(), &[("aa", &team("core")), ("bb", &team("web"))]);
        let (view, _, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.simulate_keystrokes("c");
        vcx.run_until_parked();
        let modal = view.read_with(&vcx, |w, _| w.quick_create_view()).unwrap();
        let shown = |vcx: &VisualTestContext| {
            modal.read_with(vcx, |m, cx| {
                m.required_field_input("team")
                    .unwrap()
                    .read(cx)
                    .value()
                    .to_string()
            })
        };
        assert_eq!(shown(&vcx), "core");

        vcx.update(|window, cx| modal.update(cx, |m, cx| m.select_project_by_id("bb", window, cx)));
        vcx.run_until_parked();

        assert_eq!(shown(&vcx), "web");
        assert!(!modal.read_with(&vcx, |m, cx| m.has_form_text(cx)));
    }

    #[gpui::test]
    fn quick_create_more_keeps_modal_open_clears_inputs_and_keeps_project(cx: &mut TestAppContext) {
        let (_dir, home, _, _) = seed_md_and_db();
        let (view, handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.select_nav(NavTarget::Project("db".into()), window, cx);
                w.open_quick_create(window, cx);
            });
        });
        vcx.run_until_parked();

        let modal = view.read_with(&vcx, |w, _| w.quick_create_view()).unwrap();
        assert_eq!(
            modal.read_with(&vcx, |m, _| m.selected_project_id().to_string()),
            "db"
        );

        vcx.update(|window, cx| {
            modal.update(cx, |m, cx| {
                m.set_create_more(true, cx);
                m.body_textarea()
                    .update(cx, |s, cx| s.set_value("Batch body", window, cx));
                m.focus_title(window, cx);
            });
        });
        vcx.simulate_input("[alpha] First batch");
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());

        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            modal.read_with(vcx, |m, _| m.status_notice() == Some("Created DB-1"))
        });

        assert!(view.read_with(&vcx, |w, _| w.quick_create_view().is_some()));
        assert_eq!(
            view.read_with(&vcx, |w, _| w
                .model()
                .transient_toast
                .as_deref()
                .map(str::to_string)),
            Some("Created DB-1".into())
        );
        assert_eq!(
            modal.read_with(&vcx, |m, cx| (
                m.selected_project_id().to_string(),
                m.create_more(),
                m.title_input().read(cx).value().to_string(),
                m.body_textarea().read(cx).value().to_string(),
            )),
            ("db".into(), true, String::new(), String::new())
        );

        vcx.simulate_input("Second batch");
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            modal.read_with(vcx, |m, _| m.status_notice() == Some("Created DB-2"))
        });

        let svc = CadetService::new(home);
        let snap = svc.load_project("db", test_today()).unwrap();
        assert_eq!(snap.tasks.len(), 2);
        assert!(snap.tasks.iter().any(|t| t.summary.title == "First batch"));
        assert!(snap.tasks.iter().any(|t| t.summary.title == "Second batch"));
    }

    #[gpui::test]
    fn quick_create_empty_workspace_shows_toast_instead_of_modal(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("empty-cadet");
        std::fs::create_dir_all(&home).unwrap();

        let (view, _, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });

        vcx.simulate_keystrokes("c");
        vcx.run_until_parked();

        assert!(view.read_with(&vcx, |w, _| w.quick_create_view().is_none()));
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().transient_toast.clone()),
            Some("No projects registered. Run `cadet project add` first.".into())
        );
    }

    #[gpui::test]
    fn global_quick_capture_opens_modal_and_reopens_closed_main_window(cx: &mut TestAppContext) {
        let (_dir, home, _, _) = seed_md_and_db();
        let (view, _, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });

        vcx.update(|_, cx| {
            let reg = view.read(cx).shortcuts().registry.clone();
            let action = gpui_shortcutkit::action::ActionRef::new(
                crate::shortcuts::CTX_GLOBAL,
                GlobalAction::QuickCapture.id(),
            );
            gpui_shortcutkit::GpuiShortcutRegistry::dispatch_global_action(&reg, &action, cx);
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.quick_create_view().is_some())
        });

        let dir2 = tempfile::tempdir().unwrap();
        let home2 = dir2.path().join("cadet2");
        let md2 = dir2.path().join("md2");
        std::fs::create_dir_all(&md2).unwrap();
        write_project_toml(
            &md2.join("project.toml"),
            "md2",
            "MD2",
            "M2",
            "states = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]",
        );
        let mut reg = Registry::load_from(home2.clone()).unwrap();
        reg.upsert_project(Project {
            id: "md2".into(),
            path: Some(md2),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.save().unwrap();

        cx.executor().allow_parking();
        cx.update(gpui_component::init);
        let config = DesktopConfig {
            cadet_home: home2,
            enable_global_hotkeys: false,
            enable_watcher: false,
            watcher_poll_interval: None,
        };
        let controller = cx.update(|cx| MainWindowController::new(config, cx));
        controller.set_today_override(Some(test_today()));
        cx.update(|cx| controller.open_or_focus(cx));

        let deadline = Instant::now() + Duration::from_secs(5);
        let first_handle = loop {
            cx.run_until_parked();
            if let SecondaryWindowSlot::Open(h) = controller.slot()
                && controller
                    .active_view()
                    .is_some_and(|v| v.read_with(cx, |w, _| w.model().workspace_loaded))
            {
                break h;
            }
            assert!(Instant::now() < deadline, "timed out opening main window");
            std::thread::sleep(Duration::from_millis(10));
        };

        let _ = first_handle.update(cx, |_, window, _| window.remove_window());
        cx.run_until_parked();
        assert!(controller.slot().handle().is_none());

        cx.update(|cx| {
            controller
                .shortcuts()
                .dispatch_global_action(GlobalAction::QuickCapture, cx);
        });

        let deadline2 = Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if controller.slot().handle().is_some()
                && controller
                    .active_view()
                    .is_some_and(|v| v.read_with(cx, |w, _| w.quick_create_view().is_some()))
            {
                break;
            }
            assert!(
                Instant::now() < deadline2,
                "timed out reopening main window for QuickCapture"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn external_editor_command_prefers_gui_editor_and_falls_back_to_os_opener() {
        let p = Path::new("/tmp/task.md");
        let (prog, args) = external_editor_command(p, None);
        #[cfg(target_os = "macos")]
        assert_eq!(prog, "open");
        #[cfg(not(target_os = "macos"))]
        assert_eq!(prog, "xdg-open");
        assert_eq!(args, vec![OsString::from("/tmp/task.md")]);

        let (blank_prog, _) = external_editor_command(p, Some("   "));
        assert_eq!(blank_prog, prog);

        let (custom_prog, custom_args) = external_editor_command(p, Some("code --wait -n"));
        assert_eq!(custom_prog, "code");
        assert_eq!(
            custom_args,
            vec![
                OsString::from("--wait"),
                OsString::from("-n"),
                OsString::from("/tmp/task.md")
            ]
        );

        let (open_prog, open_args) =
            external_editor_command(p, Some("open -a \"Visual Studio Code\""));
        assert_eq!(open_prog, "open");
        assert_eq!(
            open_args,
            vec![
                OsString::from("-a"),
                OsString::from("Visual Studio Code"),
                OsString::from("/tmp/task.md")
            ]
        );

        let (quoted_prog, quoted_args) = external_editor_command(
            p,
            Some("\"/Applications/Visual Studio Code.app/Contents/MacOS/Electron\" --wait"),
        );
        assert_eq!(
            quoted_prog,
            "/Applications/Visual Studio Code.app/Contents/MacOS/Electron"
        );
        assert_eq!(
            quoted_args,
            vec![OsString::from("--wait"), OsString::from("/tmp/task.md")]
        );

        let (single_prog, single_args) =
            external_editor_command(p, Some("'my editor' --flag=\"a b\" my\\ arg"));
        assert_eq!(single_prog, "my editor");
        assert_eq!(
            single_args,
            vec![
                OsString::from("--flag=a b"),
                OsString::from("my arg"),
                OsString::from("/tmp/task.md")
            ]
        );

        let (_, dash_args) = external_editor_command(Path::new("-notes.md"), None);
        assert_eq!(dash_args, vec![OsString::from("./-notes.md")]);
        let (_, custom_dash_args) =
            external_editor_command(Path::new("-notes.md"), Some("code --wait"));
        assert_eq!(
            custom_dash_args,
            vec![OsString::from("--wait"), OsString::from("./-notes.md")]
        );
    }

    #[gpui::test]
    fn quick_create_validates_empty_title_resets_use_default_due_and_reconciles_invisible_selection(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, md_dir, _db_path) = seed_md_and_db();
        std::fs::write(
            md_dir.join("project.toml"),
            "[project]\nid = \"md\"\nname = \"Markdown\"\nprefix = \"MD\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\n\
             [defaults]\ndue = \"+2d\"\n",
        )
        .unwrap();

        let svc = CadetService::new(home.clone());
        svc.create_task(
            "md",
            CreateDraft {
                title: "Existing MD".into(),
                ..Default::default()
            },
            test_today(),
        )
        .unwrap();

        let (view, handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().workspace_loaded && w.model().selected_task().is_some()
            })
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.select_nav(NavTarget::Project("md".into()), window, cx);
            });
        });
        vcx.run_until_parked();

        vcx.simulate_keystrokes("c");
        vcx.run_until_parked();
        let modal = view.read_with(&vcx, |w, _| w.quick_create_view()).unwrap();

        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());
        vcx.run_until_parked();
        assert_eq!(
            modal.read_with(&vcx, |m, _| m.title_error().map(str::to_string)),
            Some("task title must not be empty".into())
        );
        assert!(view.read_with(&vcx, |w, _| w.model().transient_toast.is_none()));

        vcx.update(|window, cx| {
            modal.update(cx, |m, cx| m.focus_title(window, cx));
        });
        vcx.simulate_input("[urgent]");
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());
        vcx.run_until_parked();
        assert_eq!(
            modal.read_with(&vcx, |m, _| m.title_error().map(str::to_string)),
            Some("task title must not be empty".into())
        );
        assert!(view.read_with(&vcx, |w, _| w.quick_create_view().is_some()));

        vcx.update(|window, cx| {
            modal.update(cx, |m, cx| {
                m.set_no_due(true, cx);
                m.use_default_due(window, cx);
                m.title_input()
                    .update(cx, |s, cx| s.set_value("With default due", window, cx));
            });
        });
        vcx.run_until_parked();
        assert!(!modal.read_with(&vcx, |m, _| m.no_due()));

        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.quick_create_view().is_none()
                    && w.model().transient_toast.as_deref() == Some("Created MD-2")
            })
        });
        let md_snap = svc.load_project("md", test_today()).unwrap();
        let md_two = md_snap
            .tasks
            .iter()
            .find(|r| r.summary.key == TaskKey::new("MD", 2))
            .unwrap();
        assert_eq!(md_two.summary.due.as_deref(), Some("2026-08-12"));

        vcx.simulate_keystrokes("c");
        vcx.run_until_parked();
        let modal2 = view.read_with(&vcx, |w, _| w.quick_create_view()).unwrap();
        vcx.update(|window, cx| {
            modal2.update(cx, |m, cx| {
                m.select_project_by_id("db", window, cx);
                m.focus_title(window, cx);
            });
        });
        vcx.simulate_input("Off-project task");
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.quick_create_view().is_none()
                    && w.model().transient_toast.as_deref() == Some("Created DB-1")
            })
        });

        view.read_with(&vcx, |w, _| {
            let sel = w.model().selected_task().unwrap();
            assert_eq!(sel.project_id, "md");
            assert_eq!(sel.uid, md_two.summary.uid);
            assert!(
                w.model()
                    .flat_visible_tasks()
                    .iter()
                    .any(|r| r.project_id == sel.project_id && r.summary.uid == sel.uid)
            );
        });
    }

    #[gpui::test]
    fn external_editor_reports_failures_as_non_fatal_toast_and_guards_local_db(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let md_task = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Open in editor".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let db_task = svc
            .create_task(
                "db",
                CreateDraft {
                    title: "Local DB task".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let (view, handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.set_external_editor_override(Some(Some(
                    "cadet-nonexistent-editor-binary-xyz".into(),
                )));
                w.push_detail(md_task.created.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.detail_editor().is_some())
        });

        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-shift-e").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().transient_toast.as_deref().is_some_and(|m| {
                    m.contains("Failed to launch `cadet-nonexistent-editor-binary-xyz`")
                })
            })
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.set_external_editor_override(Some(Some("/usr/bin/false".into())));
                w.open_external_editor(&md_task.created, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .transient_toast
                    .as_deref()
                    .is_some_and(|m| m.contains("Editor `/usr/bin/false` failed"))
            })
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.open_external_editor(&db_task.created, cx);
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model().transient_toast.clone()),
            Some("External editor is only available for Markdown tasks.".into())
        );
    }

    #[gpui::test]
    fn detail_save_error_rolls_back_optimistic_fields_and_ignores_triage_conflict(
        cx: &mut TestAppContext,
    ) {
        use std::collections::BTreeMap;
        let (_dir, home, md_dir, _) = seed_md_and_db();
        std::fs::write(
            md_dir.join("project.toml"),
            "[project]\nid = \"md\"\nname = \"Markdown\"\nprefix = \"MD\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n\n\
             [[fields]]\nname = \"flag\"\ntype = \"bool\"\n\n\
             [[fields]]\nname = \"items\"\ntype = \"list<string>\"\n\n\
             [[fields]]\nname = \"note\"\ntype = \"str\"\n",
        )
        .unwrap();
        let svc = CadetService::new(home.clone());
        let mut fields = std::collections::BTreeMap::new();
        fields.insert("flag".into(), FieldValue::Bool(false));
        fields.insert("items".into(), FieldValue::List(vec!["a".into()]));
        fields.insert("note".into(), FieldValue::Str("keep".into()));
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Rollback target".into(),
                    fields,
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let (view, _handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(created.created.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.detail_editor().is_some())
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let mut changes = TaskChanges::default();
                changes
                    .fields
                    .insert("flag".into(), Some(FieldValue::Bool(true)));
                let mut pending = PendingDetailSave::default();
                pending.bool_values.insert("flag".into(), Some(true));
                let editor = w.detail_editor.as_mut().unwrap();
                if let Some(CustomFieldEditor::Bool { value, dirty, .. }) =
                    editor.custom_fields.get_mut("flag")
                {
                    *value = Some(true);
                    *dirty = true;
                }
                if let Some(CustomFieldEditor::List {
                    items,
                    input,
                    items_dirty,
                    ..
                }) = editor.custom_fields.get_mut("items")
                {
                    items.push("b".into());
                    *items_dirty = true;
                    input.update(cx, |s, cx| s.set_value("b", window, cx));
                }
                pending.list_commits.insert(
                    "items".into(),
                    (vec!["a".into(), "b".into()], Some("b".into()), false),
                );
                if let Some(field) = editor.custom_fields.get_mut("note") {
                    field.mark_cleared(true, window, cx);
                }
                pending.input_texts.insert("note".into(), String::new());
                let detail_gen = 999;
                w.pending_detail_saves.insert(detail_gen, pending);
                w.handle_worker_event(
                    WorkerEvent::TaskUpdated {
                        project_id: "md".into(),
                        uid: created.created.uid.clone(),
                        detail_generation: Some(detail_gen),
                        project_generation: 999,
                        result: Err(ServiceError::Message("disk error".into())),
                    },
                    window,
                    cx,
                );
            });
        });
        vcx.run_until_parked();

        view.read_with(&vcx, |w, cx| {
            let editor = w.detail_editor().unwrap();
            assert!(editor.is_dirty());
            match &editor.custom_fields["flag"] {
                CustomFieldEditor::Bool { value, error, .. } => {
                    assert_eq!(*value, Some(false));
                    assert_eq!(error.as_deref(), Some("disk error"));
                }
                _ => panic!("expected bool editor"),
            }
            match &editor.custom_fields["items"] {
                CustomFieldEditor::List {
                    items,
                    input,
                    error,
                    ..
                } => {
                    assert_eq!(*items, vec!["a".to_string(), "b".to_string()]);
                    assert_eq!(input.read(cx).value().as_ref(), "b");
                    assert_eq!(error.as_deref(), Some("disk error"));
                }
                _ => panic!("expected list editor"),
            }
            match &editor.custom_fields["note"] {
                CustomFieldEditor::Input { input, error, .. } => {
                    assert_eq!(input.read(cx).value().as_ref(), "keep");
                    assert_eq!(error.as_deref(), Some("disk error"));
                }
                _ => panic!("expected input editor"),
            }
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let field = editor.custom_fields.get_mut("items").unwrap();
                field.mark_cleared(true, window, cx);
                let mut clearing = PendingDetailSave::default();
                clearing
                    .list_commits
                    .insert("items".into(), (Vec::new(), Some(String::new()), true));
                editor.rollback_failed_save(&clearing, "disk error", window, cx);
                assert!(matches!(
                    &editor.custom_fields["items"],
                    CustomFieldEditor::List { items, cleared: false, .. } if *items == ["a"]
                ));
            });
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.pending_detail_saves
                    .insert(998, PendingDetailSave::default());
                w.queued_detail_save = Some((TaskChanges::default(), PendingDetailSave::default()));
                w.handle_worker_event(
                    WorkerEvent::TaskUpdated {
                        project_id: "md".into(),
                        uid: created.created.uid.clone(),
                        detail_generation: None,
                        project_generation: 777,
                        result: Err(ServiceError::RevisionConflict {
                            project_id: "md".into(),
                            uid: created.created.uid.clone(),
                        }),
                    },
                    window,
                    cx,
                );
            });
        });
        vcx.run_until_parked();

        view.read_with(&vcx, |w, _| {
            assert!(w.queued_detail_save.is_some());
            assert!(w.detail_editor().unwrap().conflict.is_none());
            assert_eq!(
                w.model().transient_toast.as_deref(),
                Some("Task was modified externally; retry your edit.")
            );
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.pending_detail_saves.clear();
                w.queued_detail_save = None;
                let stale_snap = w.model().project_snapshot("md").unwrap().clone();
                let _ = w.model.next_project_gen("md");
                w.model.transient_toast = None;
                w.handle_worker_event(
                    WorkerEvent::ProjectUndone {
                        project_id: "md".into(),
                        generation: 0,
                        result: Ok(UndoAnswer::Done(Box::new(UndoOutcome {
                            change: cadet_app::UndoneChange {
                                id: "1234567".into(),
                                at: jiff::Timestamp::UNIX_EPOCH,
                                changes: vec!["update MD-9".into()],
                                keys: Vec::new(),
                                tasks: Vec::new(),
                                overwrites: Vec::new(),
                                newer_version: 0,
                            },
                            not_refreshed: None,
                            field_labels: BTreeMap::new(),
                            snapshot: stale_snap.clone(),
                            changed: Vec::new(),
                            confirmed_after_lost_reply: false,
                        }))),
                    },
                    window,
                    cx,
                );
                let told = w.model().transient_toast.clone().unwrap();
                assert!(told.contains("update MD-9"), "{told}");

                let delete_gen = w.model.next_project_gen("md");
                w.handle_worker_event(
                    WorkerEvent::TaskDeleted {
                        project_id: "md".into(),
                        uid: created.created.uid.clone(),
                        generation: delete_gen,
                        result: Ok(stale_snap),
                    },
                    window,
                    cx,
                );
                assert_eq!(w.model().route, Route::List);
                assert!(w.focus_handle.is_focused(window));
            });
        });
    }

    #[gpui::test]
    fn an_own_change_that_is_read_before_its_answer_is_no_conflict(cx: &mut TestAppContext) {
        let (_dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let draft = CreateDraft {
            title: "Tagged while typing".into(),
            ..Default::default()
        };
        let task = svc.create_task("md", draft, test_today()).unwrap().created;
        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.push_detail(task.clone(), window, cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().is_some() && w.active_requests() == 0
            })
        });

        let tags = TagChange {
            add: vec!["mine".into()],
            remove: Vec::new(),
        };
        let outcome = svc
            .change_task("md", &task.uid, TaskChanges::default(), &tags, test_today())
            .unwrap();
        let revision = outcome.detail.revision.clone();
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.detail_editor.as_mut().unwrap().title_dirty = true;
                w.unanswered_changes
                    .push((task.project_id.clone(), task.uid.clone()));
                let generation = w.model.next_detail_gen();
                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation,
                        cached: false,
                        result: Ok(outcome.detail.clone()),
                    },
                    window,
                    cx,
                );
                let project_generation = w.model.next_project_gen("md");
                w.handle_worker_event(
                    WorkerEvent::TaskUpdated {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        detail_generation: None,
                        project_generation,
                        result: Ok(outcome),
                    },
                    window,
                    cx,
                );
                let editor = w.detail_editor().unwrap();
                assert!(editor.conflict.is_none());
                assert_eq!(editor.base_revision, revision);
            });
        });
    }

    #[gpui::test]
    fn keep_mine_goes_on_after_an_own_change_failed(cx: &mut TestAppContext) {
        let (_dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let draft = CreateDraft {
            title: "as it was".into(),
            ..Default::default()
        };
        let task = svc.create_task("md", draft, test_today()).unwrap().created;
        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.push_detail(task.clone(), window, cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().is_some() && w.active_requests() == 0
            })
        });
        let theirs = TaskChanges {
            body: Some("theirs".into()),
            ..Default::default()
        };
        svc.change_task("md", &task.uid, theirs, &TagChange::default(), test_today())
            .unwrap();
        let read = svc.load_task_detail("md", &task.uid).unwrap();

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |title, cx| title.set_value("mine", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });
                w.unanswered_changes
                    .push((task.project_id.clone(), task.uid.clone()));
                w.keep_mine_detail_edits(window, cx);
                let generation = w.model.next_detail_gen();
                let project_generation = w.model.next_project_gen("md");
                for event in [
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation,
                        cached: false,
                        result: Ok(read),
                    },
                    WorkerEvent::TaskMoved {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: project_generation,
                        result: Err(ServiceError::Message("refused".into())),
                    },
                ] {
                    w.handle_worker_event(event, window, cx);
                }
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.active_requests() == 0)
        });

        let stored = svc.load_task_detail("md", &task.uid).unwrap().task;
        assert_eq!(
            (stored.title.as_str(), stored.body.trim()),
            ("mine", "theirs")
        );
    }

    #[gpui::test]
    fn reload_survives_simultaneous_background_refresh_in_both_response_orderings(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let task = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Initial".into(),
                    body: "Disk v1".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap()
            .created;
        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.push_detail(task.clone(), window, cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().is_some() && w.active_requests() == 0
            })
        });

        let read_v2 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    body: Some("Disk v2".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;
        let read_v3 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    body: Some("Disk v3".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;

        // Ordering A: click response arrives first, then newer background refresh.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Unsaved A", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.reload_detail_from_disk(window, cx);
                let click_gen = w.model.detail_gen;
                w.redraw_active_detail(cx);
                let bg_gen = w.model.detail_gen;
                assert!(bg_gen > click_gen);

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: click_gen,
                        cached: false,
                        result: Ok(read_v2.clone()),
                    },
                    window,
                    cx,
                );
                {
                    let editor = w.detail_editor().unwrap();
                    assert!(editor.conflict.is_none());
                    assert!(!editor.is_dirty());
                    assert_eq!(editor.title_input.read(cx).value().as_ref(), "Initial");
                    assert_eq!(editor.body_textarea.read(cx).value().trim(), "Disk v2");
                }

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: bg_gen,
                        cached: false,
                        result: Ok(read_v3.clone()),
                    },
                    window,
                    cx,
                );
                {
                    let editor = w.detail_editor().unwrap();
                    assert!(editor.conflict.is_none());
                    assert!(!editor.is_dirty());
                    assert_eq!(editor.body_textarea.read(cx).value().trim(), "Disk v3");
                }
            });
        });

        let read_v4 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    body: Some("Disk v4".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;
        let read_v5 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    body: Some("Disk v5".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;

        // Ordering B: newer background refresh arrives first, then older click response.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Unsaved B", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.reload_detail_from_disk(window, cx);
                let click_gen = w.model.detail_gen;
                w.redraw_active_detail(cx);
                let bg_gen = w.model.detail_gen;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: bg_gen,
                        cached: false,
                        result: Ok(read_v5.clone()),
                    },
                    window,
                    cx,
                );
                {
                    let editor = w.detail_editor().unwrap();
                    assert!(editor.conflict.is_none());
                    assert!(!editor.is_dirty());
                    assert_eq!(editor.title_input.read(cx).value().as_ref(), "Initial");
                    assert_eq!(editor.body_textarea.read(cx).value().trim(), "Disk v5");
                }

                // A newer edit started after Reload completed must survive the late click response.
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Fresh edit", window, cx));
                editor.title_dirty = true;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: click_gen,
                        cached: false,
                        result: Ok(read_v4),
                    },
                    window,
                    cx,
                );
                {
                    let editor = w.detail_editor().unwrap();
                    assert!(editor.title_dirty);
                    assert_eq!(editor.title_input.read(cx).value().as_ref(), "Fresh edit");
                    assert_eq!(editor.body_textarea.read(cx).value().trim(), "Disk v5");
                }
            });
        });
    }

    #[gpui::test]
    fn keep_mine_survives_simultaneous_background_refresh_in_both_response_orderings(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let task = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Initial".into(),
                    body: "Disk v1".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap()
            .created;
        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.push_detail(task.clone(), window, cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().is_some() && w.active_requests() == 0
            })
        });

        let read_v2 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    body: Some("Theirs v2".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;

        // Ordering A: click response arrives first, then background refresh; newer user edit is preserved.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Mine v1", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.keep_mine_detail_edits(window, cx);
                let click_gen = w.model.detail_gen;
                w.redraw_active_detail(cx);
                let bg_gen = w.model.detail_gen;

                // User edits further while the reload is in flight.
                let title = w.detail_editor.as_ref().unwrap().title_input.clone();
                title.update(cx, |t, cx| t.set_value("Mine v2", window, cx));

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: click_gen,
                        cached: false,
                        result: Ok(read_v2.clone()),
                    },
                    window,
                    cx,
                );
                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: bg_gen,
                        cached: false,
                        result: Ok(read_v2),
                    },
                    window,
                    cx,
                );
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.pending_detail_saves.is_empty() && w.active_requests() == 0
            })
        });
        let stored = svc.load_task_detail("md", &task.uid).unwrap().task;
        assert_eq!(
            (stored.title.as_str(), stored.body.trim()),
            ("Mine v2", "Theirs v2")
        );

        let read_v3 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    body: Some("Theirs v3".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;
        let read_v4 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    body: Some("Theirs v4".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;

        // Ordering B: newer background refresh arrives first, then older click response.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Mine v3", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.keep_mine_detail_edits(window, cx);
                let click_gen = w.model.detail_gen;
                w.redraw_active_detail(cx);
                let bg_gen = w.model.detail_gen;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: bg_gen,
                        cached: false,
                        result: Ok(read_v4),
                    },
                    window,
                    cx,
                );
                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: click_gen,
                        cached: false,
                        result: Ok(read_v3),
                    },
                    window,
                    cx,
                );
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.pending_detail_saves.is_empty() && w.active_requests() == 0
            })
        });
        let stored = svc.load_task_detail("md", &task.uid).unwrap().task;
        assert_eq!(
            (stored.title.as_str(), stored.body.trim()),
            ("Mine v3", "Theirs v4")
        );
    }

    #[gpui::test]
    fn conflict_clicks_survive_cached_and_fresh_responses_in_both_orderings(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let task = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Initial".into(),
                    body: "Cached v1".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap()
            .created;
        let stale_cached = svc.load_task_detail("md", &task.uid).unwrap();
        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.push_detail(task.clone(), window, cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().is_some() && w.active_requests() == 0
            })
        });

        let fresh_v2 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    body: Some("Fresh v2".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;

        // Reload: cached background response first, then fresh click response.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Unsaved cached 1", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.reload_detail_from_disk(window, cx);
                let click_gen = w.model.detail_gen;
                w.redraw_active_detail(cx);
                let bg_gen = w.model.detail_gen;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: bg_gen,
                        cached: true,
                        result: Ok(stale_cached.clone()),
                    },
                    window,
                    cx,
                );
                assert!(w.detail_editor().unwrap().conflict.is_some());

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: click_gen,
                        cached: false,
                        result: Ok(fresh_v2.clone()),
                    },
                    window,
                    cx,
                );
                let editor = w.detail_editor().unwrap();
                assert!(editor.conflict.is_none());
                assert!(!editor.is_dirty());
                assert_eq!(editor.body_textarea.read(cx).value().trim(), "Fresh v2");
            });
        });

        // Reload: fresh click response first, then stale cached background response.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Unsaved cached 2", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.reload_detail_from_disk(window, cx);
                let click_gen = w.model.detail_gen;
                w.redraw_active_detail(cx);
                let bg_gen = w.model.detail_gen;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: click_gen,
                        cached: false,
                        result: Ok(fresh_v2.clone()),
                    },
                    window,
                    cx,
                );
                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: bg_gen,
                        cached: true,
                        result: Ok(stale_cached.clone()),
                    },
                    window,
                    cx,
                );
                let editor = w.detail_editor().unwrap();
                assert!(editor.conflict.is_none());
                assert!(!editor.is_dirty());
                assert_eq!(editor.body_textarea.read(cx).value().trim(), "Fresh v2");
            });
        });

        // Keep Mine: cached background response first, then fresh click response.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Mine over fresh", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.keep_mine_detail_edits(window, cx);
                let click_gen = w.model.detail_gen;
                w.redraw_active_detail(cx);
                let bg_gen = w.model.detail_gen;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: bg_gen,
                        cached: true,
                        result: Ok(stale_cached),
                    },
                    window,
                    cx,
                );
                assert!(w.pending_detail_saves.is_empty());

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: click_gen,
                        cached: false,
                        result: Ok(fresh_v2.clone()),
                    },
                    window,
                    cx,
                );
                assert!(!w.pending_detail_saves.is_empty());
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.pending_detail_saves.is_empty() && w.active_requests() == 0
            })
        });
        let stored = svc.load_task_detail("md", &task.uid).unwrap().task;
        assert_eq!(
            (stored.title.as_str(), stored.body.trim()),
            ("Mine over fresh", "Fresh v2")
        );

        // Keep Mine: fresh click response first, then stale cached background response.
        let fresh_v3 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    body: Some("Fresh v3".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Mine fresh first", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.keep_mine_detail_edits(window, cx);
                let click_gen = w.model.detail_gen;
                w.redraw_active_detail(cx);
                let bg_gen = w.model.detail_gen;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: click_gen,
                        cached: false,
                        result: Ok(fresh_v3.clone()),
                    },
                    window,
                    cx,
                );
                assert!(!w.pending_detail_saves.is_empty());

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: bg_gen,
                        cached: true,
                        result: Ok(fresh_v2),
                    },
                    window,
                    cx,
                );
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.pending_detail_saves.is_empty() && w.active_requests() == 0
            })
        });
        let stored = svc.load_task_detail("md", &task.uid).unwrap().task;
        assert_eq!(
            (stored.title.as_str(), stored.body.trim()),
            ("Mine fresh first", "Fresh v3")
        );
    }

    #[gpui::test]
    fn stale_conflict_click_response_does_not_affect_other_task_after_navigation(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let task_a = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Task A".into(),
                    body: "Body A".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap()
            .created;
        let task_b = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Task B".into(),
                    body: "Body B".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap()
            .created;
        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.push_detail(task_a.clone(), window, cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().is_some() && w.active_requests() == 0
            })
        });

        let detail_a = svc
            .change_task(
                "md",
                &task_a.uid,
                TaskChanges {
                    body: Some("Body A v2".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;

        let mut stale_reload_gen = 0;
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });
                w.reload_detail_from_disk(window, cx);
                stale_reload_gen = w.model.detail_gen;
                w.push_detail(task_b.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor()
                    .is_some_and(|e| e.matches("md", &task_b.uid))
                    && w.active_requests() == 0
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Edited B", window, cx));
                editor.title_dirty = true;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task_a.uid.clone(),
                        generation: stale_reload_gen,
                        cached: false,
                        result: Ok(detail_a.clone()),
                    },
                    window,
                    cx,
                );

                let editor = w.detail_editor().unwrap();
                assert!(editor.matches("md", &task_b.uid));
                assert!(editor.title_dirty);
                assert_eq!(editor.title_input.read(cx).value().as_ref(), "Edited B");
                assert!(w.pending_detail_saves.is_empty());
            });
        });

        // Navigate back to A cleanly and ensure the stale pre-navigation response is still ignored.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.detail_editor.as_mut().unwrap().discard_title(window, cx);
                w.push_detail(task_a.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor()
                    .is_some_and(|e| e.matches("md", &task_a.uid))
                    && w.active_requests() == 0
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("New edit on A", window, cx));
                editor.title_dirty = true;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task_a.uid.clone(),
                        generation: stale_reload_gen,
                        cached: false,
                        result: Ok(detail_a),
                    },
                    window,
                    cx,
                );

                let editor = w.detail_editor().unwrap();
                assert!(editor.title_dirty);
                assert_eq!(
                    editor.title_input.read(cx).value().as_ref(),
                    "New edit on A"
                );
                assert!(w.pending_detail_saves.is_empty());
            });
        });
    }

    #[gpui::test]
    fn conflict_clicks_handle_preclick_refresh_error_and_intervening_write(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let task = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Initial".into(),
                    body: "Disk v1".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap()
            .created;
        let stale_v1 = svc.load_task_detail("md", &task.uid).unwrap();
        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.push_detail(task.clone(), window, cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().is_some() && w.active_requests() == 0
            })
        });

        let fresh_v2 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    body: Some("Disk v2".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;

        // Pre-click background refresh arriving after Keep Mine must not fire early.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Mine after preclick", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.redraw_active_detail(cx);
                let pre_gen = w.model.detail_gen;
                w.keep_mine_detail_edits(window, cx);
                let click_gen = w.model.detail_gen;
                assert!(click_gen > pre_gen);

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: pre_gen,
                        cached: false,
                        result: Ok(stale_v1),
                    },
                    window,
                    cx,
                );
                assert!(w.pending_detail_saves.is_empty());

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: click_gen,
                        cached: false,
                        result: Ok(fresh_v2.clone()),
                    },
                    window,
                    cx,
                );
                assert!(!w.pending_detail_saves.is_empty());
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.pending_detail_saves.is_empty() && w.active_requests() == 0
            })
        });
        let stored = svc.load_task_detail("md", &task.uid).unwrap().task;
        assert_eq!(
            (stored.title.as_str(), stored.body.trim()),
            ("Mine after preclick", "Disk v2")
        );

        // Fresh load error with a concurrent cached-only redraw clears pending Reload.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Keep after err", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.reload_detail_from_disk(window, cx);
                let click_gen = w.model.detail_gen;
                // Simulate a remote cached-only redraw bumping detail_gen without a fresh fetch.
                let _cached_only_gen = w.model.next_detail_gen();

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: click_gen,
                        cached: false,
                        result: Err(ServiceError::Message("network error".into())),
                    },
                    window,
                    cx,
                );
                assert!(w.detail_force_reload.is_none());

                let later_gen = w.model.next_detail_gen();
                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: later_gen,
                        cached: false,
                        result: Ok(fresh_v2.clone()),
                    },
                    window,
                    cx,
                );
                let editor = w.detail_editor().unwrap();
                assert!(editor.title_dirty);
                assert_eq!(
                    editor.title_input.read(cx).value().as_ref(),
                    "Keep after err"
                );
            });
        });

        // A write that bumps detail_min_gen clears an earlier pending Reload.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Keep after write", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.reload_detail_from_disk(window, cx);
                assert!(w.detail_force_reload.is_some());

                w.request_add_prerequisite("nonexistent".into(), cx);
                assert!(w.detail_force_reload.is_none());

                let later_gen = w.model.next_detail_gen();
                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: later_gen,
                        cached: false,
                        result: Ok(fresh_v2),
                    },
                    window,
                    cx,
                );
                let editor = w.detail_editor().unwrap();
                assert!(editor.title_dirty);
                assert_eq!(
                    editor.title_input.read(cx).value().as_ref(),
                    "Keep after write"
                );
            });
        });
    }

    #[gpui::test]
    fn reload_preserves_edit_made_after_click_before_reply_in_both_orderings(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let task = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Initial".into(),
                    body: "Disk v1".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap()
            .created;
        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.push_detail(task.clone(), window, cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().is_some() && w.active_requests() == 0
            })
        });

        let read_v2 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    body: Some("Disk v2".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;
        let read_v3 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    body: Some("Disk v3".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;

        // Ordering A: edit after Reload click before either reply; click response arrives first.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let body = editor.body_textarea.clone();
                body.update(cx, |b, cx| b.set_value("Pre-click body A", window, cx));
                editor.body_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.reload_detail_from_disk(window, cx);
                let click_gen = w.model.detail_gen;
                w.redraw_active_detail(cx);
                let bg_gen = w.model.detail_gen;

                let editor = w.detail_editor.as_mut().unwrap();
                assert!(editor.body_dirty);
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Post-click title A", window, cx));
                editor.title_dirty = true;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: click_gen,
                        cached: false,
                        result: Ok(read_v2.clone()),
                    },
                    window,
                    cx,
                );
                {
                    let editor = w.detail_editor().unwrap();
                    assert!(editor.conflict.is_none());
                    assert!(editor.title_dirty);
                    assert!(!editor.body_dirty);
                    assert_eq!(
                        editor.title_input.read(cx).value().as_ref(),
                        "Post-click title A"
                    );
                    assert_eq!(editor.body_textarea.read(cx).value().trim(), "Disk v2");
                }

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: bg_gen,
                        cached: false,
                        result: Ok(read_v3.clone()),
                    },
                    window,
                    cx,
                );
                {
                    let editor = w.detail_editor().unwrap();
                    assert!(editor.title_dirty);
                    assert_eq!(
                        editor.title_input.read(cx).value().as_ref(),
                        "Post-click title A"
                    );
                    assert!(
                        editor
                            .conflict
                            .as_ref()
                            .and_then(|c| c.latest_detail.as_ref())
                            .is_some_and(|d| d.task.body.trim() == "Disk v3")
                    );
                }
            });
        });

        let read_v4 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    body: Some("Disk v4".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;
        let read_v5 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    body: Some("Disk v5".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;

        // Ordering B: edit after Reload click before either reply; background refresh arrives first.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let body = editor.body_textarea.clone();
                body.update(cx, |b, cx| b.set_value("Pre-click body B", window, cx));
                editor.body_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.reload_detail_from_disk(window, cx);
                let click_gen = w.model.detail_gen;
                w.redraw_active_detail(cx);
                let bg_gen = w.model.detail_gen;

                let editor = w.detail_editor.as_mut().unwrap();
                assert!(editor.body_dirty);
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Post-click title B", window, cx));
                editor.title_dirty = true;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: bg_gen,
                        cached: false,
                        result: Ok(read_v5),
                    },
                    window,
                    cx,
                );
                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: click_gen,
                        cached: false,
                        result: Ok(read_v4),
                    },
                    window,
                    cx,
                );
                let editor = w.detail_editor().unwrap();
                assert!(editor.conflict.is_none());
                assert!(editor.title_dirty);
                assert!(!editor.body_dirty);
                assert_eq!(
                    editor.title_input.read(cx).value().as_ref(),
                    "Post-click title B"
                );
                assert_eq!(editor.body_textarea.read(cx).value().trim(), "Disk v5");
            });
        });

        // Same-field collision: disk also changed title while user typed a post-click title.
        let read_v6 = svc
            .change_task(
                "md",
                &task.uid,
                TaskChanges {
                    title: Some("Disk title v6".into()),
                    body: Some("Disk v6".into()),
                    ..Default::default()
                },
                &TagChange::default(),
                test_today(),
            )
            .unwrap()
            .detail;
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let body = editor.body_textarea.clone();
                body.update(cx, |b, cx| b.set_value("Pre-click body C", window, cx));
                editor.body_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.reload_detail_from_disk(window, cx);
                let click_gen = w.model.detail_gen;

                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Post-click title C", window, cx));
                editor.title_dirty = true;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: click_gen,
                        cached: false,
                        result: Ok(read_v6),
                    },
                    window,
                    cx,
                );
                let editor = w.detail_editor().unwrap();
                assert!(editor.title_dirty);
                assert!(!editor.body_dirty);
                assert_eq!(
                    editor.title_input.read(cx).value().as_ref(),
                    "Post-click title C"
                );
                assert_eq!(editor.body_textarea.read(cx).value().trim(), "Disk v6");
                assert!(
                    editor
                        .conflict
                        .as_ref()
                        .and_then(|c| c.latest_detail.as_ref())
                        .is_some_and(|d| d.task.title == "Disk title v6")
                );
            });
        });

        // Schema change during Reload must not silently drop a newly typed custom field value.
        let mut read_v7 = svc.load_task_detail("md", &task.uid).unwrap();
        let old_def = cadet_core::FieldDef {
            name: "owner".into(),
            ty: cadet_core::FieldType::Str,
            required: false,
            default: None,
            label: None,
        };
        let new_def = cadet_core::FieldDef {
            name: "owner".into(),
            ty: cadet_core::FieldType::Enum(vec!["alice".into(), "bob".into()]),
            required: false,
            default: None,
            label: None,
        };
        let mut with_old_schema = read_v7.clone();
        with_old_schema.config.fields.push(old_def);
        read_v7.config.fields.push(new_def);
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.detail_editor
                    .as_mut()
                    .unwrap()
                    .apply_reload(with_old_schema, window, cx);
                let editor = w.detail_editor.as_mut().unwrap();
                let body = editor.body_textarea.clone();
                body.update(cx, |b, cx| b.set_value("Pre-click body D", window, cx));
                editor.body_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.reload_detail_from_disk(window, cx);
                let click_gen = w.model.detail_gen;

                let editor = w.detail_editor.as_mut().unwrap();
                let CustomFieldEditor::Input { input, dirty, .. } =
                    editor.custom_fields.get_mut("owner").unwrap()
                else {
                    panic!("expected string custom field editor");
                };
                let input = input.clone();
                *dirty = true;
                input.update(cx, |i, cx| i.set_value("charlie", window, cx));

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: task.uid.clone(),
                        generation: click_gen,
                        cached: false,
                        result: Ok(read_v7),
                    },
                    window,
                    cx,
                );
                let editor = w.detail_editor().unwrap();
                assert!(!editor.body_dirty);
                assert!(editor.conflict.is_some());
                let CustomFieldEditor::Input { input, dirty, .. } =
                    editor.custom_fields.get("owner").unwrap()
                else {
                    panic!("expected newly typed custom field editor to be preserved");
                };
                assert!(*dirty);
                assert_eq!(input.read(cx).value().as_ref(), "charlie");
            });
        });
    }

    #[gpui::test]
    fn queued_background_save_preserves_postclick_and_superseded_reload_and_keep_mine(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let uid = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        seed_cached_source_pair(&home, &[(uid, 1, "todo", vec![])], &[]);
        let reg = Registry::load_from(home.clone()).unwrap();
        let proj = reg.source_project("studio", "alf").unwrap();
        let target = cadet_sources::outbox::target(&proj).unwrap();
        cadet_app::outbox::Outbox::open(&reg.root)
            .unwrap()
            .record_project_target(&target, true)
            .unwrap();

        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().workspace_loaded && w.queue_enabled("studio/alf")
            })
        });
        let task_ref = TaskRef {
            project_id: "studio/alf".into(),
            uid: uid.into(),
            key: cadet_core::TaskKey::new("ALF", 1),
        };
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.push_detail(task_ref.clone(), window, cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().is_some() && w.active_requests() == 0
            })
        });

        let base_detail = view.read_with(&vcx, |w, _| w.detail_editor().unwrap().detail.clone());
        let mut detail_v2 = base_detail.clone();
        detail_v2.task.body = "Queued v2".into();
        detail_v2.revision = cadet_core::revision(&detail_v2.task);
        let mut detail_v3 = base_detail.clone();
        detail_v3.task.body = "Queued v3".into();
        detail_v3.revision = cadet_core::revision(&detail_v3.task);

        // Ordering A: queued cached Reload reply first, then background refresh; post-click edit survives.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let body = editor.body_textarea.clone();
                body.update(cx, |b, cx| b.set_value("Pre-click queued A", window, cx));
                editor.body_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.reload_detail_from_disk(window, cx);
                assert!(w.detail_force_reload.is_some());
                let click_gen = w.model.detail_gen;
                w.redraw_active_detail(cx);
                let bg_gen = w.model.detail_gen;

                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Post-click queued A", window, cx));
                editor.title_dirty = true;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "studio/alf".into(),
                        uid: uid.into(),
                        generation: click_gen,
                        cached: true,
                        result: Ok(detail_v2.clone()),
                    },
                    window,
                    cx,
                );
                {
                    let editor = w.detail_editor().unwrap();
                    assert!(editor.conflict.is_none());
                    assert!(editor.title_dirty);
                    assert!(!editor.body_dirty);
                    assert_eq!(
                        editor.title_input.read(cx).value().as_ref(),
                        "Post-click queued A"
                    );
                    assert_eq!(editor.body_textarea.read(cx).value().trim(), "Queued v2");
                }

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "studio/alf".into(),
                        uid: uid.into(),
                        generation: bg_gen,
                        cached: true,
                        result: Ok(detail_v3.clone()),
                    },
                    window,
                    cx,
                );
                {
                    let editor = w.detail_editor().unwrap();
                    assert!(editor.title_dirty);
                    assert_eq!(
                        editor.title_input.read(cx).value().as_ref(),
                        "Post-click queued A"
                    );
                    assert!(
                        editor
                            .conflict
                            .as_ref()
                            .and_then(|c| c.latest_detail.as_ref())
                            .is_some_and(|d| d.task.body.trim() == "Queued v3")
                    );
                }
            });
        });

        // Ordering B: queued background refresh arrives first, then older click reply.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let body = editor.body_textarea.clone();
                body.update(cx, |b, cx| b.set_value("Pre-click queued B", window, cx));
                editor.body_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.reload_detail_from_disk(window, cx);
                let click_gen = w.model.detail_gen;
                w.redraw_active_detail(cx);
                let bg_gen = w.model.detail_gen;

                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Post-click queued B", window, cx));
                editor.title_dirty = true;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "studio/alf".into(),
                        uid: uid.into(),
                        generation: bg_gen,
                        cached: true,
                        result: Ok(detail_v3.clone()),
                    },
                    window,
                    cx,
                );
                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "studio/alf".into(),
                        uid: uid.into(),
                        generation: click_gen,
                        cached: true,
                        result: Ok(detail_v2.clone()),
                    },
                    window,
                    cx,
                );
                let editor = w.detail_editor().unwrap();
                assert!(editor.conflict.is_none());
                assert!(editor.title_dirty);
                assert!(!editor.body_dirty);
                assert_eq!(
                    editor.title_input.read(cx).value().as_ref(),
                    "Post-click queued B"
                );
                assert_eq!(editor.body_textarea.read(cx).value().trim(), "Queued v3");
            });
        });

        // Superseded Reload: a queued background save clears pending Reload and ignores its reply.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Queued save wins", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.reload_detail_from_disk(window, cx);
                assert!(w.detail_force_reload.is_some());
                let stale_reload_gen = w.model.detail_gen;

                w.commit_detail_title(window, cx);
                assert!(w.detail_force_reload.is_none());

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "studio/alf".into(),
                        uid: uid.into(),
                        generation: stale_reload_gen,
                        cached: true,
                        result: Ok(detail_v2),
                    },
                    window,
                    cx,
                );
                let editor = w.detail_editor().unwrap();
                assert_eq!(
                    editor.title_input.read(cx).value().as_ref(),
                    "Queued save wins"
                );
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.pending_detail_saves.is_empty() && w.active_requests() == 0
            })
        });

        // Queued Keep Mine survives a simultaneous background refresh on cached replies.
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let editor = w.detail_editor.as_mut().unwrap();
                let title = editor.title_input.clone();
                title.update(cx, |t, cx| t.set_value("Queued keep mine", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                w.keep_mine_detail_edits(window, cx);
                let click_gen = w.model.detail_gen;
                w.redraw_active_detail(cx);
                let _bg_gen = w.model.detail_gen;

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "studio/alf".into(),
                        uid: uid.into(),
                        generation: click_gen,
                        cached: true,
                        result: Ok(detail_v3),
                    },
                    window,
                    cx,
                );
                assert!(!w.pending_detail_saves.is_empty());
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.pending_detail_saves.is_empty() && w.active_requests() == 0
            })
        });
        let final_title = view.read_with(&vcx, |w, cx| {
            w.detail_editor()
                .unwrap()
                .title_input
                .read(cx)
                .value()
                .to_string()
        });
        assert_eq!(final_title, "Queued keep mine");
    }

    #[gpui::test]
    fn sidebar_resize_drags_clamps_persists_and_restores_across_restarts(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let (view, _handle, mut vcx) = open_test_window(home.clone(), cx);

        view.read_with(&vcx, |w, _| {
            assert_eq!(w.sidebar_width(), DEFAULT_SIDEBAR_WIDTH);
        });

        vcx.update(|_window, cx| {
            view.update(cx, |w, cx| {
                w.start_sidebar_resize(224.0, cx);
                w.update_sidebar_resize(314.0, 1220.0, cx);
                assert_eq!(w.sidebar_width(), 314);
                w.update_sidebar_resize(900.0, 1220.0, cx);
                assert_eq!(w.sidebar_width(), MAX_SIDEBAR_WIDTH);
                w.update_sidebar_resize(300.0, 1220.0, cx);
                assert_eq!(w.sidebar_width(), 300);
                w.finish_sidebar_resize(cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |_| {
            let (prefs, err) = DesktopPrefs::load_from(&home);
            err.is_none() && prefs.sidebar_width == 300
        });

        let (view2, _handle2, mut vcx2) = open_test_window(home.clone(), cx);
        view2.read_with(&vcx2, |w, _| {
            assert_eq!(w.sidebar_width(), 300);
        });

        vcx2.update(|_window, cx| {
            view2.update(cx, |w, cx| {
                w.reset_sidebar_width(cx);
            });
        });
        wait_until(&mut vcx2, Duration::from_secs(5), |_| {
            let (prefs, err) = DesktopPrefs::load_from(&home);
            err.is_none() && prefs.sidebar_width == DEFAULT_SIDEBAR_WIDTH
        });
        drop(dir);
    }

    fn write_script_editor(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\nset -e\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn read_existing_paths(file: &Path) -> Option<Vec<PathBuf>> {
        let raw = std::fs::read_to_string(file).ok()?;
        let paths: Vec<PathBuf> = raw
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
        (!paths.is_empty() && paths.iter().all(|p| p.exists())).then_some(paths)
    }

    fn wait_for_recorded_path(vcx: &mut VisualTestContext, file: &Path) -> PathBuf {
        let mut found = None;
        wait_until(vcx, Duration::from_secs(5), |_| {
            found = read_existing_paths(file).and_then(|mut p| p.pop());
            found.is_some()
        });
        found.unwrap()
    }

    fn wait_for_recorded_paths(
        vcx: &mut VisualTestContext,
        file: &Path,
        count: usize,
    ) -> Vec<PathBuf> {
        let mut found = None;
        wait_until(vcx, Duration::from_secs(5), |_| {
            found = read_existing_paths(file).filter(|p| p.len() == count);
            found.is_some()
        });
        found.unwrap()
    }

    #[gpui::test]
    fn external_editor_merges_concurrent_changes_and_advances_base_across_two_saves(
        cx: &mut TestAppContext,
    ) {
        let (dir, home, md_dir, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Merge test".into(),
                    body: "line one\nline two\nline three".into(),
                    ..Default::default()
                },
                today_local(),
            )
            .unwrap();
        let task_uid = cadet_core::TaskUid::parse(&created.created.uid).unwrap();
        let detail = svc.load_task_detail("md", &created.created.uid).unwrap();
        let task_path = PathBuf::from(detail.file_path.unwrap());

        let record_file = dir.path().join("opened-draft-path.txt");
        let script = write_script_editor(
            dir.path(),
            "editor-record.sh",
            &format!("printf '%s' \"$1\" > '{}'", record_file.display()),
        );

        let (view, _handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| !w.model().snapshot.projects.is_empty())
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.set_lock_busy_notify_after(Duration::from_millis(500));
                w.set_external_editor_override(Some(Some(script.to_string_lossy().into_owned())));
                w.open_external_editor(&created.created, cx);
            });
        });
        let draft_path = wait_for_recorded_path(&mut vcx, &record_file);
        assert_ne!(draft_path, task_path);

        let disk_before = std::fs::read_to_string(&task_path).unwrap();
        let concurrent1 = disk_before
            .replace("state: todo", "state: doing")
            .replace("line three", "LINE THREE");
        std::fs::write(&task_path, &concurrent1).unwrap();

        let draft1 = std::fs::read_to_string(&draft_path)
            .unwrap()
            .replace("line one", "LINE ONE");
        std::fs::write(&draft_path, &draft1).unwrap();

        wait_until(&mut vcx, Duration::from_secs(5), |_| {
            let now = std::fs::read_to_string(&task_path).unwrap();
            now.contains("LINE ONE")
                && now.contains("LINE THREE")
                && now.contains("state: doing")
                && Draft::others(&home, &task_uid).is_empty()
        });

        let disk_mid = std::fs::read_to_string(&task_path).unwrap();
        let concurrent2 = disk_mid.replace("line two", "LINE TWO");
        std::fs::write(&task_path, &concurrent2).unwrap();

        let draft2 = draft1.replace("LINE ONE", "LINE ONE v2");
        let tmp_save = draft_path.with_extension("md.tmp");
        std::fs::write(&tmp_save, &draft2).unwrap();
        std::fs::rename(&tmp_save, &draft_path).unwrap();

        wait_until(&mut vcx, Duration::from_secs(5), |_| {
            let now = std::fs::read_to_string(&task_path).unwrap();
            now.contains("LINE ONE v2")
                && now.contains("LINE TWO")
                && now.contains("LINE THREE")
                && now.contains("state: doing")
                && Draft::others(&home, &task_uid).is_empty()
        });
        let _ = md_dir;
    }

    #[gpui::test]
    fn external_editor_conflict_keeps_copy_and_recovers_on_next_save(cx: &mut TestAppContext) {
        let (dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Conflict test".into(),
                    body: "alpha\nbeta".into(),
                    ..Default::default()
                },
                today_local(),
            )
            .unwrap();
        let detail = svc.load_task_detail("md", &created.created.uid).unwrap();
        let task_path = PathBuf::from(detail.file_path.unwrap());

        let record_file = dir.path().join("conflict-draft-path.txt");
        let script = write_script_editor(
            dir.path(),
            "editor-conflict.sh",
            &format!("printf '%s' \"$1\" > '{}'", record_file.display()),
        );

        let (view, _handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| !w.model().snapshot.projects.is_empty())
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.set_lock_busy_notify_after(Duration::from_millis(500));
                w.set_external_editor_override(Some(Some(script.to_string_lossy().into_owned())));
                w.open_external_editor(&created.created, cx);
            });
        });
        let draft_path = wait_for_recorded_path(&mut vcx, &record_file);

        let theirs = std::fs::read_to_string(&task_path)
            .unwrap()
            .replace("alpha", "THEIRS");
        std::fs::write(&task_path, &theirs).unwrap();

        let mine_conflict = std::fs::read_to_string(&draft_path)
            .unwrap()
            .replace("alpha", "MINE");
        std::fs::write(&draft_path, &mine_conflict).unwrap();

        let draft_str = draft_path.display().to_string();
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .transient_toast
                    .as_deref()
                    .is_some_and(|m| m.contains("Conflict") && m.contains(&draft_str))
            })
        });
        assert_eq!(std::fs::read_to_string(&task_path).unwrap(), theirs);
        assert_eq!(std::fs::read_to_string(&draft_path).unwrap(), mine_conflict);

        let mine_fixed = mine_conflict
            .replace("MINE", "alpha")
            .replace("beta", "BETA_FIXED");
        std::fs::write(&draft_path, &mine_fixed).unwrap();
        wait_until(&mut vcx, Duration::from_secs(5), |_| {
            let now = std::fs::read_to_string(&task_path).unwrap();
            now.contains("THEIRS") && now.contains("BETA_FIXED")
        });
    }

    #[gpui::test]
    fn external_editor_busy_lock_retries_and_deleted_task_keeps_copy(cx: &mut TestAppContext) {
        let (dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Lock and delete".into(),
                    body: "start".into(),
                    ..Default::default()
                },
                today_local(),
            )
            .unwrap();
        let detail = svc.load_task_detail("md", &created.created.uid).unwrap();
        let task_path = PathBuf::from(detail.file_path.unwrap());

        let record_file = dir.path().join("lock-draft-path.txt");
        let script = write_script_editor(
            dir.path(),
            "editor-lock.sh",
            &format!("printf '%s' \"$1\" > '{}'", record_file.display()),
        );

        let (view, _handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| !w.model().snapshot.projects.is_empty())
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.set_lock_busy_notify_after(Duration::from_millis(500));
                w.set_external_editor_override(Some(Some(script.to_string_lossy().into_owned())));
                w.open_external_editor(&created.created, cx);
            });
        });
        let draft_path = wait_for_recorded_path(&mut vcx, &record_file);

        let reg = Registry::load_from(home.clone()).unwrap();
        let project = reg.find("md").unwrap().clone();
        let lock = reg.lock_tasks(&project, |_| {}).unwrap();

        let edited = std::fs::read_to_string(&draft_path)
            .unwrap()
            .replace("start", "during lock");
        std::fs::write(&draft_path, &edited).unwrap();

        let draft_str = draft_path.display().to_string();
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .transient_toast
                    .as_deref()
                    .is_some_and(|m| m.contains("locked") && m.contains(&draft_str))
            })
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.toast = None;
                w.toast_task = None;
                w.model.transient_toast = None;
                cx.notify();
            });
        });

        let edited_second = edited.replace("during lock", "second save during lock");
        std::fs::write(&draft_path, &edited_second).unwrap();
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .transient_toast
                    .as_deref()
                    .is_some_and(|m| m.contains("locked") && m.contains(&draft_str))
            })
        });
        drop(lock);

        wait_until(&mut vcx, Duration::from_secs(10), |_| {
            std::fs::read_to_string(&task_path)
                .unwrap()
                .contains("second save during lock")
        });

        std::fs::remove_file(&task_path).unwrap();
        let edited3 = edited_second.replace("second save during lock", "after delete");
        std::fs::write(&draft_path, &edited3).unwrap();
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .transient_toast
                    .as_deref()
                    .is_some_and(|m| m.contains(&draft_str))
            })
        });
        assert_eq!(std::fs::read_to_string(&draft_path).unwrap(), edited3);
    }

    #[gpui::test]
    fn external_editor_quits_with_pending_edit_and_next_start_names_unmerged_copy(
        cx: &mut TestAppContext,
    ) {
        let (dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Quit test".into(),
                    body: "before quit".into(),
                    ..Default::default()
                },
                today_local(),
            )
            .unwrap();
        let detail = svc.load_task_detail("md", &created.created.uid).unwrap();
        let task_path = PathBuf::from(detail.file_path.unwrap());

        let record_file = dir.path().join("quit-draft-path.txt");
        let script = write_script_editor(
            dir.path(),
            "editor-quit.sh",
            &format!("printf '%s' \"$1\" > '{}'", record_file.display()),
        );

        let (view, handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| !w.model().snapshot.projects.is_empty())
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.set_lock_busy_notify_after(Duration::from_millis(500));
                w.set_external_editor_override(Some(Some(script.to_string_lossy().into_owned())));
                w.open_external_editor(&created.created, cx);
            });
        });
        let draft_path = wait_for_recorded_path(&mut vcx, &record_file);

        let pending_edit = std::fs::read_to_string(&draft_path)
            .unwrap()
            .replace("before quit", "flushed on quit");
        std::fs::write(&draft_path, &pending_edit).unwrap();
        let _ = handle.update(&mut vcx, |_, window, cx| {
            view.update(cx, |w, cx| w.leave(Leave::Quit, window, cx));
        });

        wait_until(&mut vcx, Duration::from_secs(5), |_| {
            std::fs::read_to_string(&task_path)
                .unwrap()
                .contains("flushed on quit")
        });

        let after_quit = pending_edit.replace("flushed on quit", "saved after quit");
        std::fs::write(&draft_path, &after_quit).unwrap();

        let (view2, _handle2, mut vcx2) = open_test_window(home.clone(), cx);
        let draft_str = draft_path.display().to_string();
        wait_until(&mut vcx2, Duration::from_secs(5), |vcx| {
            view2.read_with(vcx, |w, _| {
                w.model().transient_toast.as_deref().is_some_and(|m| {
                    m.contains(&draft_str)
                        && m.contains("put the text into the task or delete the file")
                })
            })
        });
        assert!(
            !std::fs::read_to_string(&task_path)
                .unwrap()
                .contains("saved after quit")
        );
    }

    #[gpui::test]
    fn external_editor_merge_is_undone_by_cmd_z_and_open_twice_reuses_copy(
        cx: &mut TestAppContext,
    ) {
        let (dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Undo test".into(),
                    body: "before external".into(),
                    ..Default::default()
                },
                today_local(),
            )
            .unwrap();
        let detail = svc.load_task_detail("md", &created.created.uid).unwrap();
        let task_path = PathBuf::from(detail.file_path.unwrap());

        let log_file = dir.path().join("opened-paths.log");
        let script = write_script_editor(
            dir.path(),
            "editor-wait.sh",
            &format!(
                "printf '%s\\n' \"$1\" >> '{}'\nsleep 0.05\nprintf '%s\\n' \"$(cat \"$1\" | sed 's/before external/after external/')\" > \"$1\"",
                log_file.display()
            ),
        );

        let (view, handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| !w.model().snapshot.projects.is_empty())
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.set_lock_busy_notify_after(Duration::from_millis(500));
                w.set_external_editor_override(Some(Some(script.to_string_lossy().into_owned())));
                w.open_external_editor(&created.created, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            std::fs::read_to_string(&task_path)
                .unwrap()
                .contains("after external")
                && vcx.read(|cx| {
                    view.read(cx).active_requests() == 0
                        && view.read(cx).model().snapshot.projects[0].can_undo
                })
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.open_external_editor(&created.created, cx);
            });
        });
        let lines = wait_for_recorded_paths(&mut vcx, &log_file, 2);
        assert_eq!(lines[0], lines[1]);

        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-z").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |_| {
            std::fs::read_to_string(&task_path)
                .unwrap()
                .contains("before external")
        });
    }

    #[gpui::test]
    fn external_editor_reopen_after_external_change_creates_fresh_copy_and_watches_both(
        cx: &mut TestAppContext,
    ) {
        let (dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Reopen test".into(),
                    body: "line one\nline two\nline three".into(),
                    ..Default::default()
                },
                today_local(),
            )
            .unwrap();
        let detail = svc.load_task_detail("md", &created.created.uid).unwrap();
        let task_path = PathBuf::from(detail.file_path.unwrap());

        let log_file = dir.path().join("reopen-paths.log");
        let script = write_script_editor(
            dir.path(),
            "editor-reopen.sh",
            &format!("printf '%s\\n' \"$1\" >> '{}'", log_file.display()),
        );

        let (view, _handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| !w.model().snapshot.projects.is_empty())
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.set_lock_busy_notify_after(Duration::from_millis(500));
                w.set_external_editor_override(Some(Some(script.to_string_lossy().into_owned())));
                w.open_external_editor(&created.created, cx);
            });
        });
        wait_for_recorded_paths(&mut vcx, &log_file, 1);

        let external = std::fs::read_to_string(&task_path)
            .unwrap()
            .replace("state: todo", "state: doing");
        std::fs::write(&task_path, &external).unwrap();

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.open_external_editor(&created.created, cx);
            });
        });
        let lines = wait_for_recorded_paths(&mut vcx, &log_file, 2);
        assert_ne!(lines[0], lines[1]);
        assert!(
            std::fs::read_to_string(&lines[1])
                .unwrap()
                .contains("state: doing")
        );

        let edit1 = std::fs::read_to_string(&lines[0])
            .unwrap()
            .replace("line one", "LINE ONE");
        std::fs::write(&lines[0], &edit1).unwrap();
        wait_until(&mut vcx, Duration::from_secs(5), |_| {
            std::fs::read_to_string(&task_path)
                .unwrap()
                .contains("LINE ONE")
        });

        let edit2 = std::fs::read_to_string(&lines[1])
            .unwrap()
            .replace("line three", "LINE THREE");
        std::fs::write(&lines[1], &edit2).unwrap();
        wait_until(&mut vcx, Duration::from_secs(5), |_| {
            let now = std::fs::read_to_string(&task_path).unwrap();
            now.contains("LINE ONE") && now.contains("LINE THREE") && now.contains("state: doing")
        });
    }

    #[gpui::test]
    fn external_editor_gone_copy_opens_fresh_copy_and_sweep_skips_watched(cx: &mut TestAppContext) {
        let (dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Gone copy test".into(),
                    body: "initial".into(),
                    ..Default::default()
                },
                today_local(),
            )
            .unwrap();

        let log_file = dir.path().join("gone-paths.log");
        let script = write_script_editor(
            dir.path(),
            "editor-gone.sh",
            &format!("printf '%s\\n' \"$1\" >> '{}'", log_file.display()),
        );

        let (view, _handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| !w.model().snapshot.projects.is_empty())
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.set_lock_busy_notify_after(Duration::from_millis(500));
                w.set_external_editor_override(Some(Some(script.to_string_lossy().into_owned())));
                w.open_external_editor(&created.created, cx);
            });
        });
        let first_path = wait_for_recorded_path(&mut vcx, &log_file);
        std::fs::remove_dir_all(first_path.parent().unwrap()).unwrap();

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.open_external_editor(&created.created, cx);
            });
        });
        let mut second = None;
        wait_until(&mut vcx, Duration::from_secs(5), |_| {
            let paths: Vec<PathBuf> = std::fs::read_to_string(&log_file)
                .ok()
                .map(|s| {
                    s.lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .map(PathBuf::from)
                        .collect()
                })
                .unwrap_or_default();
            second = paths.get(1).filter(|p| p.exists()).cloned();
            second.is_some()
        });
        let second_path = second.unwrap();
        assert_ne!(first_path, second_path);
        assert!(second_path.exists());

        let future = SystemTime::now() + Duration::from_secs(8 * 24 * 60 * 60);
        Draft::sweep_excluding(
            &home,
            future,
            &[second_path.parent().unwrap().to_path_buf()],
        );
        assert!(second_path.exists());
    }

    #[gpui::test]
    fn external_editor_keeps_watching_after_window_closes_without_quitting(
        cx: &mut TestAppContext,
    ) {
        let (dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Cmd-W test".into(),
                    body: "before close".into(),
                    ..Default::default()
                },
                today_local(),
            )
            .unwrap();
        let detail = svc.load_task_detail("md", &created.created.uid).unwrap();
        let task_path = PathBuf::from(detail.file_path.unwrap());

        let record_file = dir.path().join("cmdw-draft-path.txt");
        let script = write_script_editor(
            dir.path(),
            "editor-cmdw.sh",
            &format!("printf '%s' \"$1\" > '{}'", record_file.display()),
        );

        cx.executor().allow_parking();
        cx.update(gpui_component::init);
        let controller = cx.update(|cx| {
            let ctrl = MainWindowController::new(
                DesktopConfig {
                    cadet_home: home.clone(),
                    enable_global_hotkeys: false,
                    enable_watcher: false,
                    watcher_poll_interval: None,
                },
                cx,
            );
            ctrl.open_or_focus(cx);
            ctrl
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if controller
                .active_view()
                .is_some_and(|v| v.read_with(cx, |w, _| !w.model().snapshot.projects.is_empty()))
            {
                break;
            }
            assert!(Instant::now() < deadline, "timed out opening main window");
            std::thread::sleep(Duration::from_millis(10));
        }

        let view = controller.active_view().unwrap();
        cx.update(|cx| {
            view.update(cx, |w, cx| {
                w.set_external_editor_override(Some(Some(script.to_string_lossy().into_owned())));
                w.open_external_editor(&created.created, cx);
            });
        });

        let deadline2 = Instant::now() + Duration::from_secs(5);
        let draft_path = loop {
            cx.run_until_parked();
            if let Some(path) = read_existing_paths(&record_file).and_then(|mut p| p.pop()) {
                break path;
            }
            assert!(Instant::now() < deadline2, "timed out waiting for editor");
            std::thread::sleep(Duration::from_millis(10));
        };

        cx.update(|cx| {
            controller.close_active_window(cx);
        });
        let deadline3 = Instant::now() + Duration::from_secs(5);
        while controller.active_view().is_some() {
            cx.run_until_parked();
            assert!(Instant::now() < deadline3, "timed out closing window");
            std::thread::sleep(Duration::from_millis(10));
        }

        let edited = std::fs::read_to_string(&draft_path)
            .unwrap()
            .replace("before close", "saved after window closed");
        std::fs::write(&draft_path, &edited).unwrap();

        let deadline4 = Instant::now() + Duration::from_secs(5);
        while !std::fs::read_to_string(&task_path)
            .unwrap()
            .contains("saved after window closed")
        {
            cx.run_until_parked();
            assert!(Instant::now() < deadline4, "timed out merging after Cmd+W");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[gpui::test]
    fn external_editor_recovers_when_window_closes_with_unanswered_merge(cx: &mut TestAppContext) {
        let (dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Unanswered merge test".into(),
                    body: "initial".into(),
                    ..Default::default()
                },
                today_local(),
            )
            .unwrap();
        let detail = svc.load_task_detail("md", &created.created.uid).unwrap();
        let task_path = PathBuf::from(detail.file_path.unwrap());

        let record_file = dir.path().join("unanswered-draft-path.txt");
        let script = write_script_editor(
            dir.path(),
            "editor-unanswered.sh",
            &format!("printf '%s' \"$1\" > '{}'", record_file.display()),
        );

        cx.executor().allow_parking();
        cx.update(gpui_component::init);
        let controller = cx.update(|cx| {
            let ctrl = MainWindowController::new(
                DesktopConfig {
                    cadet_home: home.clone(),
                    enable_global_hotkeys: false,
                    enable_watcher: false,
                    watcher_poll_interval: None,
                },
                cx,
            );
            ctrl.open_or_focus(cx);
            ctrl
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if controller
                .active_view()
                .is_some_and(|v| v.read_with(cx, |w, _| !w.model().snapshot.projects.is_empty()))
            {
                break;
            }
            assert!(Instant::now() < deadline, "timed out opening main window");
            std::thread::sleep(Duration::from_millis(10));
        }

        let view = controller.active_view().unwrap();
        cx.update(|cx| {
            view.update(cx, |w, cx| {
                w.set_external_editor_override(Some(Some(script.to_string_lossy().into_owned())));
                w.open_external_editor(&created.created, cx);
            });
        });

        let deadline2 = Instant::now() + Duration::from_secs(5);
        let draft_path = loop {
            cx.run_until_parked();
            if let Some(path) = read_existing_paths(&record_file).and_then(|mut p| p.pop()) {
                break path;
            }
            assert!(Instant::now() < deadline2, "timed out waiting for editor");
            std::thread::sleep(Duration::from_millis(10));
        };

        let reg = Registry::load_from(home.clone()).unwrap();
        let project = reg.find("md").unwrap().clone();
        let lock = reg.lock_tasks(&project, |_| {}).unwrap();

        let edited1 = std::fs::read_to_string(&draft_path)
            .unwrap()
            .replace("initial", "while closing");
        std::fs::write(&draft_path, &edited1).unwrap();

        let deadline3 = Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            let in_window = view.read_with(cx, |w, _| {
                w.external_edits
                    .borrow()
                    .window_merging
                    .contains(&draft_path)
            });
            if in_window {
                break;
            }
            assert!(
                Instant::now() < deadline3,
                "timed out waiting for window_merging"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let handle = match controller.slot() {
            SecondaryWindowSlot::Open(h) => h,
            _ => panic!("expected open window"),
        };
        let _ = handle.update(cx, |_, window, _| window.remove_window());
        let deadline4 = Instant::now() + Duration::from_secs(5);
        while controller.active_view().is_some() {
            cx.run_until_parked();
            assert!(Instant::now() < deadline4, "timed out removing window");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(view);
        cx.run_until_parked();
        drop(lock);

        let deadline4b = Instant::now() + Duration::from_secs(5);
        while !std::fs::read_to_string(&task_path)
            .unwrap()
            .contains("while closing")
        {
            cx.run_until_parked();
            assert!(
                Instant::now() < deadline4b,
                "timed out waiting for recovered merge of first edit"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let edited2 = edited1.replace("while closing", "after window dropped");
        std::fs::write(&draft_path, &edited2).unwrap();

        let deadline5 = Instant::now() + Duration::from_secs(5);
        while !std::fs::read_to_string(&task_path)
            .unwrap()
            .contains("after window dropped")
        {
            cx.run_until_parked();
            assert!(
                Instant::now() < deadline5,
                "timed out merging after window dropped; task_path={:?}, draft_path={:?}",
                std::fs::read_to_string(&task_path),
                std::fs::read_to_string(&draft_path),
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[gpui::test]
    fn external_editor_refuses_non_task_and_recovers_on_next_good_save(cx: &mut TestAppContext) {
        let (dir, home, _, _) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Non-task guard".into(),
                    body: "before bad save".into(),
                    ..Default::default()
                },
                today_local(),
            )
            .unwrap();
        let detail = svc.load_task_detail("md", &created.created.uid).unwrap();
        let task_path = PathBuf::from(detail.file_path.unwrap());
        let crlf_bytes = std::fs::read_to_string(&task_path)
            .unwrap()
            .replace('\n', "\r\n");
        std::fs::write(&task_path, &crlf_bytes).unwrap();
        let task_bytes_before = std::fs::read(&task_path).unwrap();

        let record_file = dir.path().join("nontask-draft-path.txt");
        let script = write_script_editor(
            dir.path(),
            "editor-nontask.sh",
            &format!("printf '%s' \"$1\" > '{}'", record_file.display()),
        );

        let (view, handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| !w.model().snapshot.projects.is_empty())
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.set_external_editor_override(Some(Some(script.to_string_lossy().into_owned())));
                w.open_external_editor(&created.created, cx);
            });
        });
        let draft_path = wait_for_recorded_path(&mut vcx, &record_file);
        let draft_str = draft_path.display().to_string();

        let unclosed_frontmatter = crlf_bytes.replacen("\r\n---\r\n", "\r\n", 1);
        std::fs::write(&draft_path, &unclosed_frontmatter).unwrap();
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .transient_toast
                    .as_deref()
                    .is_some_and(|m| m.contains("no longer a task") && m.contains(&draft_str))
            })
        });
        assert_eq!(std::fs::read(&task_path).unwrap(), task_bytes_before);

        let good_save = crlf_bytes.replace("before bad save", "after good save");
        std::fs::write(&draft_path, &good_save).unwrap();
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            std::fs::read_to_string(&task_path)
                .unwrap()
                .contains("after good save")
                && vcx.read(|cx| {
                    view.read(cx).active_requests() == 0
                        && view.read(cx).model().snapshot.projects[0].can_undo
                })
        });

        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-z").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |_| {
            std::fs::read(&task_path).unwrap() == task_bytes_before
        });
    }

    fn make_remote_row(
        project_id: &str,
        project_name: &str,
        prefix: &str,
        uid: &str,
        num: u32,
        state: &str,
        deps: Vec<String>,
    ) -> crate::service::TaskRow {
        crate::service::TaskRow {
            progress: None,
            project_id: project_id.into(),
            project_name: project_name.into(),
            project_prefix: prefix.into(),
            backend: cadet_registry::BackendKind::Remote,
            summary: cadet_store_sqlite::TaskSummary {
                uid: uid.into(),
                key: cadet_core::TaskKey::new(prefix, num),
                title: format!("{project_name} {num}"),
                state: state.into(),
                due: None,
                priority: cadet_core::Priority::Normal,
                tags: Vec::new(),
                depends_on: deps,
                parent: None,
                fields: std::collections::BTreeMap::new(),
                updated: None,
            },
            waits: Vec::new(),
            is_eligible: true,
            eligibility_unknown: false,
            is_terminal: state == "done",
            is_overdue: false,
            is_due_today: false,
        }
    }

    fn remote_project_cfg(id: &str, prefix: &str) -> cadet_core::ProjectConfig {
        cadet_core::ProjectConfig::parse(&format!(
            "[project]\nid = \"{id}\"\nprefix = \"{prefix}\"\n\n[workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
        ))
        .unwrap()
    }

    fn seed_cached_source_pair(
        home: &Path,
        alf_tasks: &[(&str, u32, &str, Vec<String>)],
        bet_tasks: &[(&str, u32, &str, Vec<String>)],
    ) {
        std::fs::create_dir_all(home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "[sources.studio]\ntype = \"cadet\"\nurl = \"http://127.0.0.1:1\"\n",
        )
        .unwrap();
        let reg = Registry::load_from(home.to_path_buf()).unwrap();
        let index = cadet_store_sqlite::SqliteIndex::open(&reg.index_path()).unwrap();
        index
            .record_listing(
                "studio",
                "http://127.0.0.1:1",
                &["alf".into(), "bet".into()],
                1000,
            )
            .unwrap();
        let cache_one = |proj_id: &str,
                         remote_name: &str,
                         prefix: &str,
                         rows: &[(&str, u32, &str, Vec<String>)]| {
            let proj = reg.source_project("studio", remote_name).unwrap();
            index.bind_source(proj_id, &proj.location(), None).unwrap();
            index
                    .cache_project_config(
                        proj_id,
                        &format!(
                            "[project]\nid = \"{proj_id}\"\nprefix = \"{prefix}\"\n\n[workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
                        ),
                    )
                    .unwrap();
            let tasks: Vec<cadet_core::Task> = rows
                .iter()
                .map(|(uid, num, state, deps)| cadet_core::Task {
                    uid: cadet_core::TaskUid::parse(uid).unwrap(),
                    key: cadet_core::TaskKey::new(prefix, *num),
                    title: format!("{prefix} {num}"),
                    state: (*state).into(),
                    priority: cadet_core::Priority::Normal,
                    tags: Vec::new(),
                    due: None,
                    depends_on: deps.clone(),
                    parent: None,
                    created: jiff::Timestamp::UNIX_EPOCH,
                    updated: jiff::Timestamp::UNIX_EPOCH,
                    fields: std::collections::BTreeMap::new(),
                    possible_duplicate_of: None,
                    renumbered_from: None,
                    body: String::new(),
                })
                .collect();
            index.cache_upsert_tasks(proj_id, &tasks).unwrap();
            index.record_sync(proj_id, 1000).unwrap();
            index.record_snapshot(proj_id, "cached-hash").unwrap();
            assert!(cadet_sources::open_cached(&reg, &proj).unwrap().is_some());
        };
        cache_one("studio/alf", "alf", "ALF", alf_tasks);
        cache_one("studio/bet", "bet", "BET", bet_tasks);
    }

    fn remote_snapshot(
        id: &str,
        remote_name: &str,
        prefix: &str,
        tasks: Vec<crate::service::TaskRow>,
        problem: Option<crate::remote::RemoteProblem>,
    ) -> ProjectSnapshot {
        let project = Project {
            id: id.into(),
            backend: BackendKind::Remote,
            path: None,
            place: None,
            url: Some("http://127.0.0.1:1".into()),
            source: Some("studio".into()),
            token_env: None,
            remote_project: Some(remote_name.into()),
            dirs: Vec::new(),
        };
        let binding = Some(project.location());
        ProjectSnapshot {
            project,
            config: Some(remote_project_cfg(id, prefix)),
            tasks,
            warnings: Vec::new(),
            error: None,
            lock_busy: false,
            pending_adoption: 0,
            earliest_pending_since_ms: None,
            can_undo: false,
            reconciled_clean: true,
            known_paths: HashSet::new(),
            db_stamp: None,
            md_stamp: None,
            remote: Some(crate::remote::RemoteState {
                queue: Default::default(),
                outbox_target: None,
                names: Default::default(),
                synced_ms: Some(1000),
                listed: true,
                storage: None,
                access: cadet_sources::ProjectAccess::Listed,
                capabilities: cadet_core::SourceCapabilities::full(),
                binding,
                token_fingerprint: None,
                problem,
            }),
        }
    }

    #[gpui::test]
    fn source_project_loaded_refreshes_dependent_waits_and_detail_without_dropping_in_flight_or_listed(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().to_path_buf();
        let alf_uid1 = cadet_core::TaskUid::generate().as_str().to_string();
        let alf_uid2 = cadet_core::TaskUid::generate().as_str().to_string();
        let bet_uid1 = cadet_core::TaskUid::generate().as_str().to_string();
        let bet_uid2 = cadet_core::TaskUid::generate().as_str().to_string();

        seed_cached_source_pair(
            &home,
            &[
                (&alf_uid1, 1, "doing", Vec::new()),
                (
                    &alf_uid2,
                    2,
                    "todo",
                    vec![bet_uid1.clone(), bet_uid2.clone()],
                ),
            ],
            &[
                (&bet_uid1, 1, "done", Vec::new()),
                (&bet_uid2, 2, "todo", Vec::new()),
            ],
        );

        let (view, handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| w.model.snapshot.projects.len() == 2)
        });

        let mut t2 = make_remote_row(
            "studio/alf",
            "Alpha",
            "ALF",
            &alf_uid2,
            2,
            "todo",
            vec![bet_uid1.clone(), bet_uid2.clone()],
        );
        t2.is_eligible = false;
        let wait1 = cadet_core::Dependency {
            uid: bet_uid1.clone(),
            project: Some("studio/bet".into()),
            key: Some("BET-1".into()),
            title: Some("BET 1".into()),
            state: Some("todo".into()),
            reason: Some("unfinished"),
        };
        let wait2 = cadet_core::Dependency {
            uid: bet_uid2.clone(),
            project: Some("studio/bet".into()),
            key: Some("BET-2".into()),
            title: Some("BET 2".into()),
            state: Some("todo".into()),
            reason: Some("unfinished"),
        };
        t2.waits = vec![wait1.clone(), wait2.clone()];

        let mut alf_snap = remote_snapshot(
            "studio/alf",
            "alf",
            "ALF",
            vec![
                make_remote_row(
                    "studio/alf",
                    "Alpha",
                    "ALF",
                    &alf_uid1,
                    1,
                    "doing",
                    Vec::new(),
                ),
                t2,
            ],
            Some(crate::remote::RemoteProblem::new(
                crate::remote::ProblemKind::Unreachable,
                "offline",
            )),
        );
        let bet_before = remote_snapshot(
            "studio/bet",
            "bet",
            "BET",
            vec![
                make_remote_row(
                    "studio/bet",
                    "Beta",
                    "BET",
                    &bet_uid1,
                    1,
                    "todo",
                    Vec::new(),
                ),
                make_remote_row(
                    "studio/bet",
                    "Beta",
                    "BET",
                    &bet_uid2,
                    2,
                    "todo",
                    Vec::new(),
                ),
            ],
            None,
        );
        let bet_after = remote_snapshot(
            "studio/bet",
            "bet",
            "BET",
            vec![
                make_remote_row(
                    "studio/bet",
                    "Beta",
                    "BET",
                    &bet_uid1,
                    1,
                    "done",
                    Vec::new(),
                ),
                make_remote_row(
                    "studio/bet",
                    "Beta",
                    "BET",
                    &bet_uid2,
                    2,
                    "todo",
                    Vec::new(),
                ),
            ],
            None,
        );

        let gen_alf = vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.model.snapshot.projects = vec![alf_snap.clone(), bet_before.clone()];
                let ga = w.model.next_project_gen("studio/alf");
                assert!(w.model.apply_project_snapshot(ga, alf_snap.clone()));
                let gb_init = w.model.next_project_gen("studio/bet");
                assert!(w.model.apply_project_snapshot(gb_init, bet_before));

                w.model.route = Route::Detail(TaskRef {
                    project_id: "studio/alf".into(),
                    uid: alf_uid2.clone(),
                    key: cadet_core::TaskKey::new("ALF", 2),
                });
                let detail_task = cadet_core::Task {
                    uid: cadet_core::TaskUid::parse(&alf_uid2).unwrap(),
                    key: cadet_core::TaskKey::new("ALF", 2),
                    title: "ALF 2".into(),
                    state: "todo".into(),
                    priority: cadet_core::Priority::Normal,
                    tags: Vec::new(),
                    due: None,
                    depends_on: vec![bet_uid1.clone(), bet_uid2.clone()],
                    parent: None,
                    created: jiff::Timestamp::UNIX_EPOCH,
                    updated: jiff::Timestamp::UNIX_EPOCH,
                    fields: std::collections::BTreeMap::new(),
                    possible_duplicate_of: None,
                    renumbered_from: None,
                    body: String::new(),
                };
                let detail = crate::service::TaskDetailData {
                    hierarchy: Default::default(),
                    parent_support: Some(true),
                    project: alf_snap.project.clone(),
                    binding: alf_snap.binding().map(str::to_owned),
                    token_fingerprint: alf_snap.token_fingerprint(),
                    outbox_target: alf_snap.outbox_target(),
                    config: remote_project_cfg("studio/alf", "ALF"),
                    revision: cadet_core::revision(&detail_task),
                    task: detail_task,
                    dependencies: vec![wait1, wait2],
                    file_path: None,
                    can_undo: false,
                };
                w.detail_editor = Some(DetailEditorState::new(detail, window, cx));

                let gb = w.model.next_project_gen("studio/bet");
                w.handle_worker_event(
                    WorkerEvent::ProjectLoaded {
                        project_id: "studio/bet".into(),
                        generation: gb,
                        result: Ok(bet_after),
                    },
                    window,
                    cx,
                );
                ga
            })
        });

        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                let snap = w.model.project_snapshot("studio/alf").unwrap();
                let row_done = snap.tasks[1].waits.len() == 1
                    && snap.tasks[1].waits[0].uid == bet_uid2
                    && !snap.tasks[1].is_eligible;
                let detail_done = w.detail_editor.as_ref().is_some_and(|e| {
                    e.detail.dependencies.len() == 2
                        && e.detail.dependencies[0].uid == bet_uid1
                        && e.detail.dependencies[0].reason.is_none()
                        && e.detail.dependencies[0].state.as_deref() == Some("done")
                        && e.detail.dependencies[1].uid == bet_uid2
                        && e.detail.dependencies[1].reason == Some("unfinished")
                        && e.detail.dependencies[1].state.as_deref() == Some("todo")
                });
                row_done && detail_done
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let snap = w.model.project_snapshot("studio/alf").unwrap();
                assert!(snap.remote.as_ref().unwrap().listed);
                assert!(snap.remote.as_ref().unwrap().problem.is_some());
                assert_eq!(snap.tasks[0].summary.state, "doing");

                // Stale EligibilityRefreshed computed for older depends_on must be skipped.
                let stale = std::collections::BTreeMap::from([(
                    alf_uid2.clone(),
                    crate::service::CachedTaskEligibility {
                        progress: None,
                        depends_on: vec![bet_uid1.clone()],
                        eligibility: cadet_app::TaskEligibility {
                            waits: Vec::new(),
                            is_eligible: true,
                            eligibility_unknown: false,
                        },
                    },
                )]);
                w.handle_worker_event(
                    WorkerEvent::EligibilityRefreshed {
                        project_id: "studio/alf".into(),
                        result: Ok(stale),
                    },
                    window,
                    cx,
                );
                let after_stale = w.model.project_snapshot("studio/alf").unwrap();
                assert!(!after_stale.tasks[1].is_eligible);
                assert_eq!(after_stale.tasks[1].waits.len(), 1);
            })
        });

        alf_snap.tasks[0].summary.state = "done".into();
        vcx.update(|_, cx| {
            view.update(cx, |w, _| {
                assert!(w.model.apply_project_snapshot(gen_alf, alf_snap));
                assert_eq!(
                    w.model.project_snapshot("studio/alf").unwrap().tasks[0]
                        .summary
                        .state,
                    "done"
                );
            })
        });
        let _ = handle;
    }

    #[gpui::test]
    fn source_first_load_of_neighbour_clears_not_loaded_yet_on_dependent(cx: &mut TestAppContext) {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().to_path_buf();
        let alf_uid = cadet_core::TaskUid::generate().as_str().to_string();
        let bet_uid = cadet_core::TaskUid::generate().as_str().to_string();

        seed_cached_source_pair(
            &home,
            &[(&alf_uid, 1, "todo", vec![bet_uid.clone()])],
            &[(&bet_uid, 1, "done", Vec::new())],
        );

        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| w.model.snapshot.projects.len() == 2)
        });

        let mut alf_row = make_remote_row(
            "studio/alf",
            "Alpha",
            "ALF",
            &alf_uid,
            1,
            "todo",
            vec![bet_uid.clone()],
        );
        alf_row.is_eligible = false;
        alf_row.waits = vec![cadet_core::Dependency {
            uid: bet_uid.clone(),
            project: Some("studio/bet".into()),
            key: None,
            title: None,
            state: None,
            reason: Some("not_loaded_yet"),
        }];
        let alf_snap = remote_snapshot("studio/alf", "alf", "ALF", vec![alf_row], None);
        let bet_empty = remote_snapshot("studio/bet", "bet", "BET", Vec::new(), None);
        let bet_snap = remote_snapshot(
            "studio/bet",
            "bet",
            "BET",
            vec![make_remote_row(
                "studio/bet",
                "Beta",
                "BET",
                &bet_uid,
                1,
                "done",
                Vec::new(),
            )],
            None,
        );

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.model.snapshot.projects = vec![alf_snap.clone(), bet_empty.clone()];
                let ga = w.model.next_project_gen("studio/alf");
                assert!(w.model.apply_project_snapshot(ga, alf_snap));
                let gb_init = w.model.next_project_gen("studio/bet");
                assert!(w.model.apply_project_snapshot(gb_init, bet_empty));

                // First load of studio/bet (prev_states is empty).
                let gb = w.model.next_project_gen("studio/bet");
                w.handle_worker_event(
                    WorkerEvent::ProjectLoaded {
                        project_id: "studio/bet".into(),
                        generation: gb,
                        result: Ok(bet_snap),
                    },
                    window,
                    cx,
                );
            })
        });

        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                let snap = w.model.project_snapshot("studio/alf").unwrap();
                snap.tasks[0].is_eligible && snap.tasks[0].waits.is_empty()
            })
        });
    }

    #[gpui::test]
    fn local_project_loaded_refreshes_mutually_linked_dependent_and_comes_to_rest(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let today = jiff::civil::date(2026, 12, 25);
        let md1 = svc
            .create_task(
                "md",
                crate::service::CreateDraft {
                    title: "MD 1".into(),
                    ..Default::default()
                },
                today,
            )
            .unwrap();
        let db1 = svc
            .create_task(
                "db",
                crate::service::CreateDraft {
                    title: "DB 1".into(),
                    ..Default::default()
                },
                today,
            )
            .unwrap();
        let db2 = svc
            .create_task(
                "db",
                crate::service::CreateDraft {
                    title: "DB 2".into(),
                    ..Default::default()
                },
                today,
            )
            .unwrap();
        svc.add_dependency("md", &md1.created.uid, "DB-1", today)
            .unwrap();
        svc.add_dependency("db", &db2.created.uid, "MD-1", today)
            .unwrap();

        let (view, _handle, mut vcx) = open_test_window(home, cx);
        let md_before = svc.load_project("md", today).unwrap();
        let db_before = svc.load_project("db", today).unwrap();
        assert!(!md_before.tasks[0].is_eligible);

        svc.complete_task("db", &db1.created.uid, today).unwrap();
        let db_after = svc.load_project("db", today).unwrap();

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.model.snapshot.projects.push(md_before.clone());
                w.model.snapshot.projects.push(db_before.clone());
                let gm = w.model.next_project_gen("md");
                assert!(w.model.apply_project_snapshot(gm, md_before));
                let gd_init = w.model.next_project_gen("db");
                assert!(w.model.apply_project_snapshot(gd_init, db_before));

                let gd = w.model.next_project_gen("db");
                w.handle_worker_event(
                    WorkerEvent::ProjectLoaded {
                        project_id: "db".into(),
                        generation: gd,
                        result: Ok(db_after),
                    },
                    window,
                    cx,
                );
            })
        });

        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                let snap = w.model.project_snapshot("md").unwrap();
                snap.tasks[0].is_eligible && snap.tasks[0].waits.is_empty()
            })
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            view.read_with(cx, |w, _| {
                let snap = w.model.project_snapshot("md").unwrap();
                assert!(snap.tasks[0].is_eligible);
                assert!(snap.tasks[0].waits.is_empty());
            })
        });
    }

    #[gpui::test]
    fn undo_refreshes_dependent_project_waits(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let today = jiff::civil::date(2026, 12, 25);
        let md1 = svc
            .create_task(
                "md",
                crate::service::CreateDraft {
                    title: "MD 1".into(),
                    ..Default::default()
                },
                today,
            )
            .unwrap();
        let db1 = svc
            .create_task(
                "db",
                crate::service::CreateDraft {
                    title: "DB 1".into(),
                    ..Default::default()
                },
                today,
            )
            .unwrap();
        svc.add_dependency("db", &db1.created.uid, "MD-1", today)
            .unwrap();
        svc.complete_task("md", &md1.created.uid, today).unwrap();

        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.model
                    .project_snapshot("db")
                    .is_some_and(|s| s.tasks.len() == 1 && s.tasks[0].is_eligible)
            })
        });

        let UndoAnswer::Done(outcome) = svc.undo_project("md", None, today).unwrap() else {
            panic!("expected undo outcome");
        };

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let gm = w.model.next_project_gen("md");
                w.handle_worker_event(
                    WorkerEvent::ProjectUndone {
                        project_id: "md".into(),
                        generation: gm,
                        result: Ok(UndoAnswer::Done(outcome)),
                    },
                    window,
                    cx,
                );
            })
        });

        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                let snap = w.model.project_snapshot("db").unwrap();
                !snap.tasks[0].is_eligible && snap.tasks[0].waits.len() == 1
            })
        });
    }

    #[gpui::test]
    fn detail_save_crash_at_three_moments_keeps_text_shows_persistent_alert_and_keeps_working(
        cx: &mut TestAppContext,
    ) {
        use crate::service::{CrashMoment, CrashPlan};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        for (moment, expect_saved, expected_writes) in [
            (CrashMoment::Before, false, 0usize),
            (CrashMoment::During, true, 1usize),
            (CrashMoment::After, true, 1usize),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            let proj_dir = dir.path().join("aa");
            std::fs::create_dir_all(&proj_dir).unwrap();
            std::fs::write(
                proj_dir.join("project.toml"),
                "[project]\nid = \"aa\"\nname = \"Alpha\"\nprefix = \"AA\"\n\n\
                 [tasks]\nmatch = \"frontmatter\"\n\n\
                 [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
            )
            .unwrap();
            let mut reg = Registry::load_from(home.clone()).unwrap();
            reg.upsert_project(cadet_registry::Project {
                id: "aa".into(),
                path: Some(proj_dir.clone()),
                place: None,
                backend: BackendKind::Markdown,
                url: None,
                remote_project: None,
                token_env: None,
                source: None,
                dirs: vec![],
            });
            reg.set_default("aa").unwrap();
            reg.save().unwrap();

            let svc = CadetService::new(home.clone());
            let created = svc
                .create_task(
                    "aa",
                    CreateDraft {
                        title: "Original task".into(),
                        body: "Initial body".into(),
                        ..Default::default()
                    },
                    test_today(),
                )
                .unwrap();

            let (view, _handle, mut vcx) = open_test_window(home.clone(), cx);
            wait_until(&mut vcx, Duration::from_secs(5), |cx| {
                view.read_with(cx, |w, _| {
                    w.model.workspace_loaded && w.model.project_snapshot("aa").is_some()
                })
            });

            let task_ref = created.created.clone();
            vcx.update(|window, cx| {
                view.update(cx, |w, cx| w.push_detail(task_ref.clone(), window, cx));
            });
            wait_until(&mut vcx, Duration::from_secs(5), |cx| {
                view.read_with(cx, |w, _| w.detail_editor.is_some())
            });

            let typed_title = format!("Edited title ({moment:?})");
            vcx.update(|window, cx| {
                view.update(cx, |w, cx| {
                    let input = w.detail_editor.as_ref().unwrap().title_input.clone();
                    input.update(cx, |s, cx| s.focus(window, cx));
                });
            });
            vcx.simulate_keystrokes("cmd-a");
            vcx.simulate_input(&typed_title);
            vcx.run_until_parked();
            assert!(
                view.read_with(&vcx, |w, _| w.detail_editor.as_ref().unwrap().title_dirty),
                "expected title_dirty after typing"
            );

            let write_count = Arc::new(AtomicUsize::new(0));
            vcx.update(|_, cx| {
                view.update(cx, |w, _| {
                    w.set_crash_plan(Some(CrashPlan {
                        moment,
                        project_id: Some("aa".into()),
                        message: format!("boom {moment:?}"),
                        fired: false,
                        write_count: Arc::clone(&write_count),
                    }));
                });
            });

            let gen_before_crash = view.read_with(&vcx, |w, _| {
                w.model.applied_project_gens.get("aa").copied().unwrap_or(0)
            });
            vcx.update(|window, cx| {
                view.update(cx, |w, cx| {
                    w.keep_mine_detail_edits(window, cx);
                });
            });

            wait_until(&mut vcx, Duration::from_secs(5), |cx| {
                view.read_with(cx, |w, _| !w.persistent_alerts().is_empty())
            });

            let alerts = view.read_with(&vcx, |w, _| w.persistent_alerts());
            assert_eq!(alerts.len(), 1, "{moment:?}");
            let expected_phrase = if expect_saved {
                "may not have been saved"
            } else {
                "was not saved"
            };
            assert!(
                alerts[0].contains(expected_phrase)
                    && alerts[0].contains("Original task")
                    && alerts[0].contains("Refreshing Alpha")
                    && !alerts[0].contains("Reloaded"),
                "unexpected alert for {moment:?}: {}",
                alerts[0]
            );

            let expected_list_title = if expect_saved {
                typed_title.clone()
            } else {
                "Original task".to_string()
            };
            wait_until(&mut vcx, Duration::from_secs(5), |cx| {
                view.read_with(cx, |w, _| {
                    w.model.applied_project_gens.get("aa").copied().unwrap_or(0) > gen_before_crash
                        && w.active_requests == 0
                        && w.model
                            .project_snapshot("aa")
                            .and_then(|p| p.tasks.first())
                            .is_some_and(|r| r.summary.title == expected_list_title)
                })
            });

            let still_typed = vcx.update(|_, cx| {
                view.read(cx)
                    .detail_editor
                    .as_ref()
                    .unwrap()
                    .title_input
                    .read(cx)
                    .value()
                    .to_string()
            });
            assert_eq!(still_typed, typed_title, "{moment:?}");
            assert_eq!(
                write_count.load(Ordering::SeqCst),
                expected_writes,
                "{moment:?}"
            );

            vcx.executor()
                .advance_clock(TOAST_DURATION + Duration::from_secs(5));
            vcx.run_until_parked();
            let create_gen = vcx.update(|_, cx| {
                view.update(cx, |w, cx| {
                    w.set_crash_plan(None);
                    w.request_create_task(
                        "aa".into(),
                        CreateDraft {
                            title: "After crash".into(),
                            ..Default::default()
                        },
                        cx,
                    )
                })
            });
            wait_until(&mut vcx, Duration::from_secs(5), |cx| {
                view.read_with(cx, |w, _| {
                    !w.pending_create_titles
                        .contains_key(&("aa".to_string(), create_gen))
                        && w.model.project_snapshot("aa").is_some_and(|p| {
                            p.tasks.iter().any(|r| {
                                r.summary.title == "After crash" && r.summary.key.number != 0
                            })
                        })
                })
            });
            assert_eq!(
                view.read_with(&vcx, |w, _| w.persistent_alerts().len()),
                1,
                "persistent alert must stay until dismissed ({moment:?})"
            );

            let alert_id = view.read_with(&vcx, |w, _| w.persistent_alerts[0].id);
            vcx.update(|_, cx| {
                view.update(cx, |w, cx| w.dismiss_persistent_alert_by_id(alert_id, cx));
            });
            assert!(view.read_with(&vcx, |w, _| w.persistent_alerts().is_empty()));

            let disk_tasks = svc.load_project("aa", test_today()).unwrap().tasks;
            assert_eq!(disk_tasks.len(), 2, "{moment:?}");
            assert!(
                disk_tasks
                    .iter()
                    .any(|t| t.summary.title == expected_list_title),
                "{moment:?}: {disk_tasks:?}"
            );
            assert!(disk_tasks.iter().any(|t| t.summary.title == "After crash"));
            vcx.update(|window, _| window.remove_window());
            vcx.run_until_parked();
        }
    }

    #[gpui::test]
    fn quick_create_crash_keeps_typed_text_and_shows_task_name_until_dismissed(
        cx: &mut TestAppContext,
    ) {
        use crate::service::{CrashMoment, CrashPlan};
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        for (moment, expected_phrase) in [
            (CrashMoment::Before, "was not saved"),
            (CrashMoment::During, "may not have been saved"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            let proj_dir = dir.path().join("aa");
            std::fs::create_dir_all(&proj_dir).unwrap();
            std::fs::write(
                proj_dir.join("project.toml"),
                "[project]\nid = \"aa\"\nname = \"Alpha\"\nprefix = \"AA\"\n\n\
                 [tasks]\nmatch = \"frontmatter\"\n\n\
                 [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n",
            )
            .unwrap();
            let mut reg = Registry::load_from(home.clone()).unwrap();
            reg.upsert_project(cadet_registry::Project {
                id: "aa".into(),
                path: Some(proj_dir),
                place: None,
                backend: BackendKind::Markdown,
                url: None,
                remote_project: None,
                token_env: None,
                source: None,
                dirs: vec![],
            });
            reg.set_default("aa").unwrap();
            reg.save().unwrap();

            let (view, handle, mut vcx) = open_test_window(home.clone(), cx);
            wait_until(&mut vcx, Duration::from_secs(5), |cx| {
                view.read_with(cx, |w, _| w.model.workspace_loaded)
            });

            vcx.simulate_keystrokes("c");
            vcx.run_until_parked();
            let modal = view.read_with(&vcx, |w, _| w.quick_create_view()).unwrap();
            vcx.simulate_input("Prepare launch notes");
            vcx.run_until_parked();

            vcx.update(|_, cx| {
                view.update(cx, |w, _| {
                    w.set_crash_plan(Some(CrashPlan {
                        moment,
                        project_id: Some("aa".into()),
                        message: "forced create crash".into(),
                        fired: false,
                        write_count: Arc::new(AtomicUsize::new(0)),
                    }));
                });
            });

            vcx.dispatch_keystroke(handle, gpui::Keystroke::parse("cmd-enter").unwrap());
            wait_until(&mut vcx, Duration::from_secs(5), |cx| {
                view.read_with(cx, |w, _| !w.persistent_alerts().is_empty())
            });

            let alerts = view.read_with(&vcx, |w, _| w.persistent_alerts());
            assert!(
                alerts[0].contains(expected_phrase)
                    && alerts[0].contains("Prepare launch notes")
                    && alerts[0].contains("Refreshing Alpha")
                    && !alerts[0].contains("Reloaded"),
                "unexpected alert for {moment:?}: {}",
                alerts[0]
            );
            assert!(view.read_with(&vcx, |w, _| w.quick_create_view().is_some()));
            let form_title =
                vcx.update(|_, cx| modal.read(cx).title_input().read(cx).value().to_string());
            assert_eq!(form_title, "Prepare launch notes");

            vcx.executor()
                .advance_clock(TOAST_DURATION + Duration::from_secs(5));
            vcx.run_until_parked();
            assert_eq!(view.read_with(&vcx, |w, _| w.persistent_alerts().len()), 1);

            if moment == CrashMoment::Before {
                vcx.update(|_, cx| {
                    view.update(cx, |w, _| w.set_crash_plan(None));
                });
                vcx.dispatch_keystroke(handle, gpui::Keystroke::parse("cmd-enter").unwrap());
                wait_until(&mut vcx, Duration::from_secs(5), |cx| {
                    view.read_with(cx, |w, _| {
                        w.model.project_snapshot("aa").is_some_and(|p| {
                            p.tasks
                                .iter()
                                .any(|r| r.summary.title == "Prepare launch notes")
                        })
                    })
                });
                assert_eq!(view.read_with(&vcx, |w, _| w.persistent_alerts().len()), 1);
            }

            let alert_id = view.read_with(&vcx, |w, _| w.persistent_alerts[0].id);
            vcx.update(|_, cx| {
                view.update(cx, |w, cx| w.dismiss_persistent_alert_by_id(alert_id, cx));
            });
            assert!(view.read_with(&vcx, |w, _| w.persistent_alerts().is_empty()));
            vcx.update(|window, _| window.remove_window());
            vcx.run_until_parked();
        }
    }

    #[gpui::test]
    fn stale_project_loaded_still_rearms_lock_retry(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let aa_dir = root.join("aa");
        std::fs::create_dir_all(&aa_dir).unwrap();
        write_project_toml(
            &aa_dir.join("project.toml"),
            "aa",
            "Alpha",
            "AA",
            "states = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]",
        );
        let mut reg = Registry::load_from(home.clone()).unwrap();
        reg.upsert_project(Project {
            id: "aa".into(),
            path: Some(aa_dir),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.save().unwrap();

        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| w.model.workspace_loaded)
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                // Project is currently lock_busy and a retry is in flight (next_at == None).
                let proj = w.model.project_snapshot("aa").unwrap().project.clone();
                let gen_busy = w.model.next_project_gen("aa");
                let busy = crate::service::lock_busy_snapshot(&proj, "locked");
                assert!(w.apply_snapshot_and_refresh_dependents(
                    gen_busy,
                    busy.clone(),
                    window,
                    cx
                ));
                // Simulate the retry timer firing (clears next_at while waiting for answer).
                w.lock_retry_state.get_mut("aa").unwrap().next_at = None;
                // A newer generation overtakes the in-flight retry.
                let gen_newer = w.model.next_project_gen("aa");
                assert!(gen_newer > gen_busy);
                w.model.project_gens.insert("aa".into(), gen_newer);

                // Now the stale retry answer arrives (generation < current).
                w.handle_worker_event(
                    WorkerEvent::ProjectLoaded {
                        project_id: "aa".into(),
                        generation: gen_busy,
                        result: Ok(busy),
                    },
                    window,
                    cx,
                );
                assert!(
                    w.lock_retry_state
                        .get("aa")
                        .and_then(|e| e.next_at)
                        .is_some(),
                    "stale ProjectLoaded must still re-arm lock retry"
                );
            });
        });
    }

    #[gpui::test]
    fn undo_in_smart_view_follows_user_issue_order_not_completion_order(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let aa_dir = root.join("aa");
        let bb_dir = root.join("bb");
        std::fs::create_dir_all(&aa_dir).unwrap();
        std::fs::create_dir_all(&bb_dir).unwrap();
        let wf = "states = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]";
        write_project_toml(&aa_dir.join("project.toml"), "aa", "Alpha", "AA", wf);
        write_project_toml(&bb_dir.join("project.toml"), "bb", "Beta", "BB", wf);
        let mut reg = Registry::load_from(home.clone()).unwrap();
        for (id, p) in [("aa", aa_dir), ("bb", bb_dir)] {
            reg.upsert_project(Project {
                id: id.into(),
                path: Some(p),
                place: None,
                backend: BackendKind::Markdown,
                url: None,
                remote_project: None,
                token_env: None,
                source: None,
                dirs: vec![],
            });
        }
        reg.save().unwrap();

        let svc = CadetService::new(home.clone());
        let aa_task = svc
            .create_task(
                "aa",
                CreateDraft {
                    title: "Alpha task".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let bb_task = svc
            .create_task(
                "bb",
                CreateDraft {
                    title: "Beta task".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let (view, handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.model.workspace_loaded && w.model.smart_view_count(SmartView::Active) == 2
            })
        });

        // Lock aa so the user's change to aa (issued FIRST) finishes AFTER bb (issued SECOND).
        let lock_aa = reg.lock_tasks(reg.find("aa").unwrap(), |_| {}).unwrap();
        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.request_complete_task(aa_task.created.clone(), cx);
                w.request_complete_task(bb_task.created.clone(), cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.model
                    .project_snapshot("bb")
                    .and_then(|p| p.tasks.first())
                    .is_some_and(|r| r.is_terminal)
            })
        });
        drop(lock_aa);
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.active_requests == 0
                    && w.model
                        .project_snapshot("aa")
                        .and_then(|p| p.tasks.first())
                        .is_some_and(|r| r.is_terminal)
            })
        });

        // aa finished LAST on the worker, but the user issued bb LAST.
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model.last_mutated_project.clone()),
            Some("bb".to_string())
        );

        vcx.update(|window, cx| view.focus_handle(cx).focus(window, cx));
        vcx.simulate_keystrokes("g a");
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-z").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.active_requests == 0
                    && w.model
                        .project_snapshot("bb")
                        .and_then(|p| p.tasks.first())
                        .is_some_and(|r| !r.is_terminal)
            })
        });
        assert!(view.read_with(&vcx, |w, _| {
            w.model
                .project_snapshot("aa")
                .and_then(|p| p.tasks.first())
                .is_some_and(|r| r.is_terminal)
        }));
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model.last_mutated_project.clone()),
            Some("aa".to_string())
        );
    }

    #[gpui::test]
    fn lock_busy_project_loaded_does_not_send_load_detail(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Open task".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| w.model.workspace_loaded)
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(created.created.clone(), window, cx)
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.detail_editor.is_some() && w.active_requests == 0
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let detail_gen_before = w.model.detail_gen;
                let proj = w.model.project_snapshot("md").unwrap().project.clone();
                let gen_busy = w.model.next_project_gen("md");
                let busy = crate::service::lock_busy_snapshot(&proj, "locked");
                w.handle_worker_event(
                    WorkerEvent::ProjectLoaded {
                        project_id: "md".into(),
                        generation: gen_busy,
                        result: Ok(busy),
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    w.model.detail_gen, detail_gen_before,
                    "lock_busy ProjectLoaded must not trigger redraw_active_detail / LoadDetail"
                );
                assert_eq!(w.active_requests, 0);

                let ws_gen = w.model.next_workspace_gen();
                let mut ws = w.model.snapshot.clone();
                if let Some(p) = ws.projects.iter_mut().find(|p| p.project.id == "md") {
                    p.lock_busy = true;
                    p.error = Some("locked".into());
                }
                w.handle_worker_event(
                    WorkerEvent::WorkspaceLoaded {
                        generation: ws_gen,
                        snapshot: ws,
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    w.model.detail_gen, detail_gen_before,
                    "lock_busy WorkspaceLoaded must not trigger redraw_active_detail / LoadDetail"
                );
                assert_eq!(w.active_requests, 0);
            });
        });
    }

    #[gpui::test]
    fn persistent_alerts_never_drop_unread_and_count_repeats(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| w.model.workspace_loaded)
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                for i in 1..=7 {
                    w.push_persistent_alert(format!("Lost change #{i}"), cx);
                }
                w.push_persistent_alert("Lost change #1", cx);
                w.push_persistent_alert("Lost change #1", cx);
                let alerts = w.persistent_alerts();
                assert_eq!(alerts.len(), 7, "no unread alert may be evicted");
                assert_eq!(alerts[0], "Lost change #1 (3×)");
                assert_eq!(alerts[6], "Lost change #7");
            });
        });
    }

    #[gpui::test]
    fn crashed_refresh_shows_alert_and_does_not_start_another_refresh(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.model.workspace_loaded && w.active_requests == 0
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let gen_before = w.model.project_gens.get("md").copied().unwrap_or(0);
                w.handle_worker_event(
                    WorkerEvent::ProjectLoaded {
                        project_id: "md".into(),
                        generation: gen_before + 1,
                        result: Err(ServiceError::Internal {
                            detail: "boom".into(),
                            was_write: false,
                            may_be_saved: false,
                        }),
                    },
                    window,
                    cx,
                );
                assert_eq!(w.persistent_alerts().len(), 1);
                assert_eq!(
                    w.active_requests, 0,
                    "crashed refresh must not schedule another refresh"
                );
                assert_eq!(
                    w.model.project_gens.get("md").copied().unwrap_or(0),
                    gen_before
                );
            });
        });
    }

    #[gpui::test]
    fn no_db_check_timer_when_no_local_db_project(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let md_dir = root.join("md");
        std::fs::create_dir_all(&md_dir).unwrap();
        write_project_toml(
            &md_dir.join("project.toml"),
            "md",
            "Markdown Only",
            "MD",
            "states = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]",
        );
        let mut reg = Registry::load_from(home.clone()).unwrap();
        reg.upsert_project(Project {
            id: "md".into(),
            path: Some(md_dir),
            place: None,
            backend: BackendKind::Markdown,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.save().unwrap();

        cx.executor().allow_parking();
        cx.update(gpui_component::init);
        let config = DesktopConfig {
            cadet_home: home,
            enable_global_hotkeys: false,
            enable_watcher: true,
            watcher_poll_interval: Some(Duration::from_millis(25)),
        };
        let mut slot = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| CadetWindow::new(config, window, cx));
            slot = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = slot.unwrap();
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| w.model.workspace_loaded)
        });
        assert!(
            view.read_with(&vcx, |w, _| w.db_check_task.is_none()),
            "must not run local-db check timer when no local-db project exists"
        );

        let (_dir2, home2, _md_dir2, _db_path2) = seed_md_and_db();
        let config2 = DesktopConfig {
            cadet_home: home2,
            enable_global_hotkeys: false,
            enable_watcher: true,
            watcher_poll_interval: Some(Duration::from_millis(25)),
        };
        let mut slot2 = None;
        let win2 = cx.add_window(|window, cx| {
            let view = cx.new(|cx| CadetWindow::new(config2, window, cx));
            slot2 = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view2 = slot2.unwrap();
        let mut vcx2 = VisualTestContext::from_window(win2.into(), cx);
        wait_until(&mut vcx2, Duration::from_secs(5), |cx| {
            view2.read_with(cx, |w, _| {
                w.model.workspace_loaded && w.active_requests == 0
            })
        });
        assert!(view2.read_with(&vcx2, |w, _| w.db_check_task.is_some()));

        vcx2.update(|_, cx| {
            view2.update(cx, |w, cx| {
                let targets_before = w.local_db_check_targets();
                assert_eq!(targets_before.len(), 1);
                let (id, stale_epoch, store, cfg) = targets_before[0].clone();
                w.unanswered_writes.push(Some(id.clone()));
                assert!(
                    w.local_db_check_targets().is_empty(),
                    "in-flight write must exclude project from stamp check targets"
                );
                w.unanswered_writes.clear();
                let current_epoch = w.db_stamp_epochs.get(&id).copied().unwrap_or(0);
                let cfg_text = std::fs::read_to_string(&cfg).unwrap();
                std::fs::write(&cfg, format!("{cfg_text}\n# comment\n")).unwrap();
                let changed_stamp = DbStamp::read(&store, &cfg);
                let stamp_before = w.db_stamps.get(&id).cloned();
                assert_ne!(Some(&changed_stamp), stamp_before.as_ref());
                let gen_before = w.model.project_gens.get(&id).copied().unwrap_or(0);

                // lock_busy local-db projects are covered by the lock retry timer and skipped here.
                w.model
                    .snapshot
                    .projects
                    .iter_mut()
                    .find(|p| p.project.id == id)
                    .unwrap()
                    .lock_busy = true;
                assert!(
                    w.local_db_check_targets().is_empty(),
                    "lock_busy local-db project must be skipped by local_db_check_targets"
                );
                w.apply_db_stamp_check(
                    vec![(id.clone(), current_epoch, changed_stamp.clone())],
                    cx,
                );
                assert_eq!(
                    w.model.project_gens.get(&id).copied().unwrap_or(0),
                    gen_before,
                    "lock_busy local-db project must not trigger stamp-check refresh"
                );
                assert_eq!(
                    w.db_stamps.get(&id).cloned(),
                    stamp_before,
                    "lock_busy local-db project must not overwrite cached stamp"
                );
                w.model
                    .snapshot
                    .projects
                    .iter_mut()
                    .find(|p| p.project.id == id)
                    .unwrap()
                    .lock_busy = false;

                w.bump_db_stamp_epoch(&id);
                w.apply_db_stamp_check(vec![(id.clone(), stale_epoch, changed_stamp)], cx);
                assert_eq!(
                    w.model.project_gens.get(&id).copied().unwrap_or(0),
                    gen_before,
                    "stale-epoch stamp check must not trigger refresh"
                );
                assert_eq!(
                    w.db_stamps.get(&id).cloned(),
                    stamp_before,
                    "stale-epoch stamp check must not overwrite cached stamp"
                );
            });
        });

        vcx2.update(|window, cx| {
            view2.update(cx, |w, cx| {
                let ws_gen = w.model.next_workspace_gen();
                let mut ws = w.model.snapshot.clone();
                ws.projects
                    .retain(|p| p.project.backend != BackendKind::LocalDb);
                w.handle_worker_event(
                    WorkerEvent::WorkspaceLoaded {
                        generation: ws_gen,
                        snapshot: ws,
                    },
                    window,
                    cx,
                );
                assert!(
                    w.db_check_task.is_none(),
                    "removing the last local-db project must stop db_check_task"
                );
                assert!(w.db_stamps.is_empty());
            });
        });
    }

    #[gpui::test]
    fn md_check_task_lifecycle_and_guards(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let db_path = root.join("only.db");
        let wf = "states = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]";
        write_project_toml(&db_path.with_extension("toml"), "db", "DB", "DB", wf);
        cadet_backend_local_db::LocalDbBackend::initialize(&cadet_backend_local_db::Place::new(
            db_path.clone(),
            db_path.with_extension("toml"),
        ))
        .unwrap();
        let mut reg = Registry::load_from(home.clone()).unwrap();
        reg.upsert_project(Project {
            id: "db".into(),
            path: Some(db_path),
            place: None,
            backend: BackendKind::LocalDb,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.save().unwrap();

        cx.executor().allow_parking();
        cx.update(gpui_component::init);
        let config = DesktopConfig {
            cadet_home: home,
            enable_global_hotkeys: false,
            enable_watcher: true,
            watcher_poll_interval: Some(Duration::from_millis(25)),
        };
        let mut slot = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| CadetWindow::new_with_silent_watcher(config, None, window, cx));
            slot = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = slot.unwrap();
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| w.model.workspace_loaded)
        });
        assert!(
            view.read_with(&vcx, |w, _| w.md_check_task.is_none()),
            "must not run markdown fallback timer when no markdown project exists"
        );

        let (_dir2, home2, md_dir2, _db_path2) = seed_md_and_db();
        let config2 = DesktopConfig {
            cadet_home: home2,
            enable_global_hotkeys: false,
            enable_watcher: true,
            watcher_poll_interval: None,
        };
        let mut slot2 = None;
        let win2 = cx.add_window(|window, cx| {
            let view = cx.new(|cx| CadetWindow::new_with_silent_watcher(config2, None, window, cx));
            slot2 = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view2 = slot2.unwrap();
        let mut vcx2 = VisualTestContext::from_window(win2.into(), cx);
        wait_until(&mut vcx2, Duration::from_secs(5), |cx| {
            view2.read_with(cx, |w, _| {
                w.model.workspace_loaded && w.active_requests == 0
            })
        });
        assert!(view2.read_with(&vcx2, |w, _| w.md_check_task.is_some()));

        vcx2.update(|_, cx| {
            view2.update(cx, |w, cx| {
                let targets_before = w.markdown_check_targets();
                assert_eq!(targets_before.len(), 1);
                let id = targets_before[0].project_id.clone();
                let stale_epoch = targets_before[0].epoch;

                w.unanswered_writes.push(Some(id.clone()));
                assert!(
                    w.markdown_check_targets().is_empty(),
                    "in-flight write must exclude markdown project from fallback targets"
                );
                w.unanswered_writes.clear();

                let current_epoch = w.md_stamp_epochs.get(&id).copied().unwrap_or(0);
                let stamp_before = w.md_stamps.get(&id).cloned();
                let cfg_path = md_dir2.join("project.toml");
                let cfg_text = std::fs::read_to_string(&cfg_path).unwrap();
                std::fs::write(&cfg_path, format!("{cfg_text}\n# comment\n")).unwrap();
                let changed_stamp = Arc::new(MarkdownStamp::read(&md_dir2));
                assert_ne!(Some(&changed_stamp), stamp_before.as_ref());
                let gen_before = w.model.project_gens.get(&id).copied().unwrap_or(0);

                w.model
                    .snapshot
                    .projects
                    .iter_mut()
                    .find(|p| p.project.id == id)
                    .unwrap()
                    .lock_busy = true;
                assert!(w.markdown_check_targets().is_empty());
                w.apply_md_stamp_check(
                    vec![(id.clone(), current_epoch, Arc::clone(&changed_stamp), true)],
                    cx,
                );
                assert_eq!(
                    w.model.project_gens.get(&id).copied().unwrap_or(0),
                    gen_before
                );
                assert_eq!(w.md_stamps.get(&id).cloned(), stamp_before);
                w.model
                    .snapshot
                    .projects
                    .iter_mut()
                    .find(|p| p.project.id == id)
                    .unwrap()
                    .lock_busy = false;

                w.bump_md_stamp_epoch(&id);
                w.apply_md_stamp_check(
                    vec![(id.clone(), stale_epoch, Arc::clone(&changed_stamp), true)],
                    cx,
                );
                assert_eq!(
                    w.model.project_gens.get(&id).copied().unwrap_or(0),
                    gen_before
                );
                assert_eq!(w.md_stamps.get(&id).cloned(), stamp_before);

                let staged_uid = cadet_core::TaskUid::generate();
                let now = jiff::Timestamp::now();
                let staged_task = cadet_core::Task {
                    uid: staged_uid.clone(),
                    key: cadet_core::TaskKey::new("MD", 99),
                    title: "Staged pending task".into(),
                    state: "todo".into(),
                    created: now,
                    updated: now,
                    due: None,
                    priority: Priority::Normal,
                    tags: vec![],
                    depends_on: vec![],
                    parent: None,
                    fields: std::collections::BTreeMap::new(),
                    body: String::new(),
                    renumbered_from: None,
                    possible_duplicate_of: None,
                };
                w.model.pending_changes.stage(
                    &id,
                    gen_before + 10,
                    cadet_app::outbox::TaskChange::create(staged_task),
                    w.today(),
                );
                w.model.refresh_pending_changes(&id);
                assert!(w.markdown_check_targets().is_empty());
                let staged_epoch = w.md_stamp_epochs.get(&id).copied().unwrap_or(0);
                w.apply_md_stamp_check(vec![(id.clone(), staged_epoch, changed_stamp, true)], cx);
                assert_eq!(
                    w.model.project_gens.get(&id).copied().unwrap_or(0),
                    gen_before
                );
                assert_eq!(w.md_stamps.get(&id).cloned(), stamp_before);
                assert!(w.model.project_snapshot(&id).is_some_and(|p| {
                    p.tasks.iter().any(|t| t.summary.uid == staged_uid.as_str())
                }));
                let mut refreshed = w
                    .model
                    .snapshot
                    .projects
                    .iter()
                    .find(|p| p.project.id == id)
                    .unwrap()
                    .clone();
                refreshed.warnings.push("external refresh".into());
                assert!(w.model.apply_project_snapshot(gen_before + 1, refreshed));
                assert!(w.model.project_snapshot(&id).is_some_and(|p| {
                    p.tasks.iter().any(|t| t.summary.uid == staged_uid.as_str())
                        && p.warnings.iter().any(|m| m == "external refresh")
                }));
                w.model.pending_changes.finish(&id, gen_before + 10);
                w.model.refresh_pending_changes(&id);
            });
        });

        vcx2.update(|window, cx| {
            view2.update(cx, |w, cx| {
                let ws_gen = w.model.next_workspace_gen();
                let mut ws = w.model.snapshot.clone();
                ws.projects
                    .retain(|p| p.project.backend != BackendKind::Markdown);
                w.handle_worker_event(
                    WorkerEvent::WorkspaceLoaded {
                        generation: ws_gen,
                        snapshot: ws,
                    },
                    window,
                    cx,
                );
                assert!(
                    w.md_check_task.is_none(),
                    "removing the last markdown project must stop md_check_task"
                );
                assert!(w.md_stamps.is_empty());
                assert!(w.md_known_rel_paths.is_empty());
            });
        });
    }

    #[gpui::test]
    fn smart_view_undo_survives_external_undo_and_during_crash(cx: &mut TestAppContext) {
        use crate::service::{CrashMoment, CrashPlan};
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let aa_dir = root.join("aa");
        let bb_dir = root.join("bb");
        std::fs::create_dir_all(&aa_dir).unwrap();
        std::fs::create_dir_all(&bb_dir).unwrap();
        let wf = "states = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]";
        write_project_toml(&aa_dir.join("project.toml"), "aa", "Alpha", "AA", wf);
        write_project_toml(&bb_dir.join("project.toml"), "bb", "Beta", "BB", wf);
        let mut reg = Registry::load_from(home.clone()).unwrap();
        for (id, p) in [("aa", aa_dir), ("bb", bb_dir)] {
            reg.upsert_project(Project {
                id: id.into(),
                path: Some(p),
                place: None,
                backend: BackendKind::Markdown,
                url: None,
                remote_project: None,
                token_env: None,
                source: None,
                dirs: vec![],
            });
        }
        reg.save().unwrap();

        let svc = CadetService::new(home.clone());
        let aa_task = svc
            .create_task(
                "aa",
                CreateDraft {
                    title: "Alpha task".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let bb_task = svc
            .create_task(
                "bb",
                CreateDraft {
                    title: "Beta task".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let (view, _handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.model.workspace_loaded && w.active_requests == 0
            })
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.request_complete_task(aa_task.created.clone(), cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| w.active_requests == 0)
        });
        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.set_crash_plan(Some(CrashPlan {
                    moment: CrashMoment::During,
                    project_id: Some("bb".into()),
                    message: "crash after bb write".into(),
                    fired: false,
                    write_count: Arc::new(AtomicUsize::new(0)),
                }));
                w.request_complete_task(bb_task.created.clone(), cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                !w.persistent_alerts().is_empty() && w.active_requests == 0
            })
        });
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model.last_mutated_project.clone()),
            Some("bb".to_string()),
            "During-crash write that landed in bb must still make bb the smart-view undo target"
        );

        vcx.update(|_, cx| {
            view.update(cx, |w, _| w.set_crash_plan(None));
        });
        let external = CadetService::new(home);
        external
            .create_task(
                "bb",
                CreateDraft {
                    title: "External BB task".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        vcx.update(|_, cx| {
            view.update(cx, |w, cx| w.request_undo_project("bb".into(), cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| w.undo_dialog().is_some())
        });
        let question = view.read_with(&vcx, |w, cx| {
            w.undo_dialog().unwrap().read(cx).question().clone()
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                if let Some((_, close)) = w.undo_question.take() {
                    close(window, cx);
                }
                w.send_undo("bb".into(), Some(Box::new(question)), cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.undo_dialog().is_none()
                    && w.active_requests == 0
                    && w.model.project_snapshot("bb").is_some_and(|p| {
                        !p.tasks
                            .iter()
                            .any(|r| r.summary.title == "External BB task")
                    })
            })
        });
        assert_eq!(
            view.read_with(&vcx, |w, _| w.model.last_mutated_project.clone()),
            Some("bb".to_string()),
            "undoing an external change in bb must not evict bb's own earlier write from smart-view undo"
        );
    }

    #[gpui::test]
    fn failed_local_write_after_overtaken_locked_refresh_still_arms_retry_and_shows_outside_change(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let db_path = root.join("work.db");
        let cfg_path = db_path.with_extension("toml");
        let wf = "states = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]";
        write_project_toml(&cfg_path, "work", "Work", "WRK", wf);
        cadet_backend_local_db::LocalDbBackend::initialize(&cadet_backend_local_db::Place::new(
            db_path.clone(),
            cfg_path.clone(),
        ))
        .unwrap();
        let mut reg = Registry::load_from(home.clone()).unwrap();
        reg.upsert_project(Project {
            id: "work".into(),
            path: Some(db_path.clone()),
            place: None,
            backend: BackendKind::LocalDb,
            url: None,
            remote_project: None,
            token_env: None,
            source: None,
            dirs: vec![],
        });
        reg.save().unwrap();

        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "work",
                CreateDraft {
                    title: "Original task".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        cx.executor().allow_parking();
        cx.update(gpui_component::init);
        let config = DesktopConfig {
            cadet_home: home.clone(),
            enable_global_hotkeys: false,
            enable_watcher: false,
            watcher_poll_interval: None,
        };
        let worker = CadetWorker::with_lock_wait_limit(home.clone(), Duration::from_millis(120));
        let mut slot = None;
        let win = cx.add_window(|window, cx| {
            let view = cx.new(|cx| CadetWindow::new_with_worker(config, Some(worker), window, cx));
            slot = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = slot.unwrap();
        let mut vcx = VisualTestContext::from_window(win.into(), cx);
        vcx.update(|_, cx| {
            view.update(cx, |w, _| w.set_lock_retry_base(Duration::from_millis(120)));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.model.workspace_loaded
                    && w.active_requests == 0
                    && w.model
                        .project_snapshot("work")
                        .is_some_and(|p| !p.lock_busy && p.error.is_none())
            })
        });

        // External program locks the project and makes a change while holding the lock.
        let reg = Registry::load_from(home).unwrap();
        let lock = reg.lock_tasks(reg.find("work").unwrap(), |_| {}).unwrap();
        let original_cfg = std::fs::read_to_string(&cfg_path).unwrap();
        std::fs::write(
            &cfg_path,
            original_cfg.replace("name = \"Work\"", "name = \"Outside Rename\""),
        )
        .unwrap();

        // 1. Stamp check sees S1, records it as seen, and sends refresh (gen N).
        // 2. User immediately issues a write (gen N+1) before the refresh answers.
        let (gen_refresh, gen_write) = vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                let targets = w.local_db_check_targets();
                assert_eq!(targets.len(), 1);
                let (id, epoch, store, cfg) = targets[0].clone();
                let s1 = DbStamp::read(&store, &cfg);
                w.apply_db_stamp_check(vec![(id, epoch, s1.clone())], cx);
                assert_eq!(w.db_stamps.get("work"), Some(&s1));
                let gen_refresh = w.model.project_gens["work"];

                w.request_complete_task(created.created.clone(), cx);
                let gen_write = w.model.project_gens["work"];
                assert_eq!(gen_write, gen_refresh + 1);
                (gen_refresh, gen_write)
            })
        });
        assert!(gen_write > gen_refresh);

        // 3. Refresh (gen N) answers "locked" and is dropped as stale; write (gen N+1) fails on lock;
        //    the failed local write requests a fresh refresh (gen N+2) which sets lock_busy and arms retry.
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.active_requests == 0
                    && w.model.project_gens.get("work").copied().unwrap_or(0) > gen_write
                    && w.model
                        .project_snapshot("work")
                        .is_some_and(|p| p.lock_busy)
                    && w.lock_retry_state.contains_key("work")
            })
        });

        // 4. Release the lock: the armed retry recovers, clears lock_busy, and shows the outside change.
        drop(lock);
        let start = Instant::now();
        loop {
            vcx.executor().advance_clock(Duration::from_millis(50));
            vcx.run_until_parked();
            let done = view.read_with(&vcx, |w, _| {
                w.active_requests == 0
                    && w.model.project_snapshot("work").is_some_and(|p| {
                        !p.lock_busy
                            && p.error.is_none()
                            && p.config
                                .as_ref()
                                .is_some_and(|c| c.name == "Outside Rename")
                    })
            });
            if done {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timed out waiting for outside change after unlock"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[gpui::test]
    fn delete_shortcut_ignored_while_typing_and_works_in_list_and_detail(cx: &mut TestAppContext) {
        let (_dir, home, md_dir, _db_path) = seed_md_and_db();
        let cfg_path = md_dir.join("project.toml");
        let existing_cfg = std::fs::read_to_string(&cfg_path).unwrap();
        std::fs::write(
            &cfg_path,
            format!("{existing_cfg}\n[[fields]]\nname = \"note\"\ntype = \"str\"\n"),
        )
        .unwrap();

        let svc = CadetService::new(home.clone());
        let first = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Keep me".into(),
                    body: "Initial body".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let (view, handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().workspace_loaded && w.model().selected_task().is_some()
            })
        });

        vcx.update(|window, cx| {
            let search = view.read(cx).search_input().clone();
            search.update(cx, |input, cx| input.focus(window, cx));
        });
        vcx.dispatch_keystroke(handle, Keystroke::parse("shift-cmd-backspace").unwrap());
        vcx.run_until_parked();
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));

        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("shift-cmd-backspace").unwrap());
        vcx.run_until_parked();
        assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
        vcx.update(|window, cx| window.close_all_dialogs(cx));
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(first.created.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().is_some() && w.active_requests() == 0
            })
        });

        vcx.update(|window, cx| {
            let title = view.read(cx).detail_editor().unwrap().title_input.clone();
            title.update(cx, |input, cx| input.focus(window, cx));
        });
        vcx.dispatch_keystroke(handle, Keystroke::parse("shift-cmd-backspace").unwrap());
        vcx.run_until_parked();
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.toggle_detail_body_edit(window, cx));
        });
        vcx.run_until_parked();
        vcx.dispatch_keystroke(handle, Keystroke::parse("shift-cmd-backspace").unwrap());
        vcx.run_until_parked();
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let CustomFieldEditor::Input { input, .. } = w
                    .detail_editor()
                    .unwrap()
                    .custom_fields
                    .get("note")
                    .expect("expected note field editor")
                else {
                    panic!("expected string input editor for note");
                };
                let input = input.clone();
                input.update(cx, |s, cx| s.focus(window, cx));
            });
        });
        vcx.dispatch_keystroke(handle, Keystroke::parse("shift-cmd-backspace").unwrap());
        vcx.run_until_parked();
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| w.handle_detail_escape(window, cx));
        });
        view.read_with(&vcx, |w, _| {
            assert_eq!(w.model().route, Route::Detail(first.created.clone()));
            assert_eq!(w.route_context, CTX_DETAIL);
        });
        vcx.dispatch_keystroke(handle, Keystroke::parse("shift-cmd-backspace").unwrap());
        vcx.run_until_parked();
        assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
        vcx.update(|window, cx| window.close_all_dialogs(cx));
        vcx.run_until_parked();

        assert!(svc.load_task_detail("md", &first.created.uid).is_ok());
    }

    #[gpui::test]
    fn unregistering_open_tasks_project_restores_list_keys_immediately(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let md_task = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Open in disappearing project".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let db_one = svc
            .create_task(
                "db",
                CreateDraft {
                    title: "Remaining one".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let db_two = svc
            .create_task(
                "db",
                CreateDraft {
                    title: "Remaining two".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let (view, _handle, mut vcx) = open_test_window(home.clone(), cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().workspace_loaded && w.model().smart_view_count(SmartView::Active) == 3
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(md_task.created.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().is_some() && w.active_requests() == 0
            })
        });

        let mut reg = Registry::load_from(home).unwrap();
        assert!(reg.remove_project("md"));
        reg.save().unwrap();

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| w.request_refresh_workspace(cx));
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_snapshot("md").is_none()
                    && w.model().route == Route::List
            })
        });

        view.read_with(&vcx, |w, _| {
            assert_eq!(w.route_context, CTX_LIST);
            assert!(w.detail_editor().is_none());
            assert_eq!(
                w.model().selected_task().map(|t| t.uid.as_str()),
                Some(db_one.created.uid.as_str())
            );
        });

        vcx.simulate_keystrokes("j");
        vcx.run_until_parked();
        view.read_with(&vcx, |w, _| {
            assert_eq!(
                w.model().selected_task().map(|t| t.uid.as_str()),
                Some(db_two.created.uid.as_str())
            );
        });

        vcx.dispatch_keystroke(_handle, Keystroke::parse("enter").unwrap());
        vcx.run_until_parked();
        view.read_with(&vcx, |w, _| {
            assert_eq!(w.model().route, Route::Detail(db_two.created.clone()));
        });
    }

    #[cfg(unix)]
    #[gpui::test]
    fn failed_list_field_save_preserves_typed_input(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt as _;

        struct RestoreMode {
            path: PathBuf,
            mode: u32,
        }
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(
                    &self.path,
                    std::fs::Permissions::from_mode(self.mode),
                );
            }
        }

        let (_dir, home, md_dir, _db_path) = seed_md_and_db();
        let cfg_path = md_dir.join("project.toml");
        let existing_cfg = std::fs::read_to_string(&cfg_path).unwrap();
        std::fs::write(
            &cfg_path,
            format!("{existing_cfg}\n[[fields]]\nname = \"links\"\ntype = \"list<string>\"\n"),
        )
        .unwrap();

        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "List field rollback".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();

        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| w.model().workspace_loaded)
        });
        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(created.created.clone(), window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.detail_editor().is_some() && w.active_requests() == 0
            })
        });

        let orig_mode = std::fs::metadata(&md_dir).unwrap().permissions().mode();
        std::fs::set_permissions(&md_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let _restore = RestoreMode {
            path: md_dir.clone(),
            mode: orig_mode,
        };

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                let CustomFieldEditor::List { input, .. } = w
                    .detail_editor()
                    .unwrap()
                    .custom_fields
                    .get("links")
                    .expect("expected links list field editor")
                else {
                    panic!("expected list editor for links");
                };
                let input = input.clone();
                input.update(cx, |s, cx| {
                    s.set_value("https://example.org/a-long-link", window, cx)
                });
                w.commit_detail_list_field_input("links", window, cx);
            });
        });
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0 && w.model().transient_toast.is_some()
            })
        });

        view.read_with(&vcx, |w, cx| {
            let editor = w.detail_editor().unwrap();
            assert!(editor.is_dirty());
            match &editor.custom_fields["links"] {
                CustomFieldEditor::List { input, error, .. } => {
                    assert_eq!(
                        input.read(cx).value().as_ref(),
                        "https://example.org/a-long-link"
                    );
                    assert!(error.is_some());
                }
                _ => panic!("expected list field editor"),
            }
        });
    }

    #[gpui::test]
    fn focus_stays_in_host_after_done_undo_and_delete_without_stealing_input_or_modal(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        svc.create_task(
            "md",
            CreateDraft {
                title: "First focus task".into(),
                ..Default::default()
            },
            test_today(),
        )
        .unwrap();
        svc.create_task(
            "md",
            CreateDraft {
                title: "Second focus task".into(),
                ..Default::default()
            },
            test_today(),
        )
        .unwrap();

        let (view, handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().workspace_loaded && w.model().smart_view_count(SmartView::Active) == 2
            })
        });

        vcx.update(|window, cx| {
            window.blur(cx);
            window.refresh();
        });
        vcx.run_until_parked();
        assert!(vcx.update(|window, cx| view.focus_handle(cx).is_focused(window)));

        vcx.simulate_keystrokes("x");
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0 && w.model().smart_view_count(SmartView::Active) == 1
            })
        });
        assert!(vcx.update(|window, cx| view.focus_handle(cx).is_focused(window)));

        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-z").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0 && w.model().smart_view_count(SmartView::Active) == 2
            })
        });
        assert!(vcx.update(|window, cx| view.focus_handle(cx).is_focused(window)));

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.select_nav(NavTarget::Project("md".into()), window, cx);
            });
        });
        vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-z").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            vcx.update(|window, cx| window.has_active_dialog(cx))
        });
        assert!(!vcx.update(|window, cx| view.focus_handle(cx).is_focused(window)));
        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(vcx.update(|window, cx| view.focus_handle(cx).is_focused(window)));

        vcx.dispatch_keystroke(handle, Keystroke::parse("shift-cmd-backspace").unwrap());
        vcx.run_until_parked();
        assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(!vcx.update(|window, cx| view.focus_handle(cx).is_focused(window)));

        vcx.dispatch_keystroke(handle, Keystroke::parse("enter").unwrap());
        wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0 && w.model().smart_view_count(SmartView::Active) == 1
            })
        });
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(vcx.update(|window, cx| view.focus_handle(cx).is_focused(window)));

        vcx.update(|window, cx| {
            let search = view.read(cx).search_input().clone();
            search.update(cx, |input, cx| input.focus(window, cx));
            window.refresh();
        });
        vcx.run_until_parked();
        assert!(vcx.update(|window, cx| {
            view.read(cx)
                .search_input()
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        }));
    }

    #[gpui::test]
    fn persistent_alerts_expose_a11y_and_dismiss_via_keyboard(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let (view, _handle, mut vcx) = open_test_window(home, cx);
        vcx.simulate_accessibility_activation();
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.model.workspace_loaded && w.active_requests == 0
            })
        });

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.push_persistent_alert("Sync failed for alpha", cx);
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });

        let raw = vcx
            .update(|window, _| window.debug_a11y_tree_json())
            .expect("a11y tree active");
        let tree: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let nodes = tree["nodes"].as_object().unwrap();
        fn elem_name(n: &serde_json::Value) -> Option<&str> {
            let s = n.get("element_id")?.as_str()?;
            Some(
                s.strip_prefix("Name(\"")
                    .and_then(|r| r.strip_suffix("\")"))
                    .unwrap_or(s),
            )
        }

        let region = nodes
            .values()
            .find(|n| elem_name(n) == Some("persistent-alerts-bar"))
            .expect("alerts region node");
        assert_eq!(region["aria"]["role"], "Region");
        assert_eq!(region["aria"]["label"], "Alerts");

        let msg = nodes
            .values()
            .find(|n| elem_name(n).is_some_and(|id| id.starts_with("persistent-alert-msg-")))
            .expect("alert message live node");
        assert_eq!(msg["aria"]["role"], "Status");
        assert_eq!(msg["aria"]["label"], "Sync failed for alpha");
        assert_eq!(msg["aria"]["value"], "Sync failed for alpha");

        let mut reached = false;
        for _ in 0..40 {
            let key = gpui::Keystroke::parse("tab").unwrap();
            vcx.simulate_event(KeyDownEvent {
                keystroke: key.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            vcx.simulate_event(gpui::KeyUpEvent { keystroke: key });
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                window.refresh();
                let _ = window.draw(cx);
            });
            let json = vcx
                .update(|window, _| window.debug_a11y_tree_json())
                .unwrap();
            let t: serde_json::Value = serde_json::from_str(&json).unwrap();
            if let Some(fk) = t["gpui_focus"].as_str()
                && let Some(node) = t["nodes"].get(fk)
                && elem_name(node).is_some_and(|id| id.starts_with("persistent-alert-dismiss-"))
            {
                assert_eq!(node["aria"]["role"], "Button");
                assert_eq!(
                    node["aria"]["label"],
                    "Dismiss alert: Sync failed for alpha"
                );
                reached = true;
                break;
            }
        }
        assert!(reached, "Tab must reach persistent alert dismiss button");

        let enter = gpui::Keystroke::parse("enter").unwrap();
        vcx.simulate_event(KeyDownEvent {
            keystroke: enter.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        vcx.simulate_event(gpui::KeyUpEvent { keystroke: enter });
        vcx.run_until_parked();

        assert!(
            view.read_with(&vcx, |w, _| w.persistent_alerts().is_empty()),
            "Enter on focused alert dismiss button must dismiss the alert"
        );

        vcx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        let tab = gpui::Keystroke::parse("tab").unwrap();
        vcx.simulate_event(KeyDownEvent {
            keystroke: tab.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        vcx.simulate_event(gpui::KeyUpEvent { keystroke: tab });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        let after_tab_json = vcx
            .update(|window, _| window.debug_a11y_tree_json())
            .unwrap();
        let after_tab: serde_json::Value = serde_json::from_str(&after_tab_json).unwrap();
        let after_fk = after_tab["gpui_focus"]
            .as_str()
            .expect("focus active after alert dismiss");
        assert_eq!(
            elem_name(&after_tab["nodes"][after_fk]),
            Some("titlebar-sidebar-toggle-btn"),
            "Tab navigation must keep working after dismissing a focused persistent alert"
        );
    }

    #[gpui::test]
    fn task_sync_ui_drop_confirm_waiting_badges_and_escape_accessibility(cx: &mut TestAppContext) {
        use cadet_app::outbox::{
            EditOptions, Outbox, OutboxProblem, OutboxProject, ProblemResolution, TaskChange,
            WaitingChange,
        };
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let created = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Original sync task".into(),
                    body: "Base description".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap();
        let base_task = svc
            .load_task_detail("md", &created.created.uid)
            .unwrap()
            .task;

        let mut edited_task = base_task.clone();
        edited_task.body = "Updated local description".into();
        let mut server_task = base_task.clone();
        server_task.body = "Updated server description".into();

        let mut temp_task = base_task.clone();
        temp_task.uid = cadet_core::TaskUid::generate();
        temp_task.key = cadet_core::TaskKey {
            prefix: "MD".into(),
            number: 0,
        };
        temp_task.title = "Queued local create".into();

        let target = OutboxProject::new("studio", "https://studio.example:7485", "work").unwrap();
        let outbox = Outbox::open(&home).unwrap();
        let wait_change = TaskChange::create(temp_task.clone());
        let wait_id = outbox.enqueue(&target, wait_change.clone()).unwrap();
        let problem_change =
            TaskChange::edit(base_task.clone(), edited_task, EditOptions::default());
        let problem_id = outbox.enqueue(&target, problem_change.clone()).unwrap();

        let (view, handle, mut vcx) = open_test_window(home, cx);
        vcx.simulate_accessibility_activation();
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.model.workspace_loaded && w.active_requests == 0
            })
        });

        let mut sync_status = crate::task_sync::SyncStatus {
            waiting: Arc::from([
                WaitingChange {
                    id: wait_id.clone(),
                    project: target.clone(),
                    change: wait_change.clone(),
                    can_take_back: true,
                },
                WaitingChange {
                    id: problem_id.clone(),
                    project: target.clone(),
                    change: problem_change.clone(),
                    can_take_back: false,
                },
            ]),
            problems: Arc::from([OutboxProblem {
                id: problem_id.clone(),
                project: target.clone(),
                change: problem_change.clone(),
                reason: "changed on the server".into(),
                retry_action: Some(ProblemResolution::UseMine),
            }]),
            server_values: Arc::new(BTreeMap::from([(
                problem_id.clone(),
                Ok(Some(server_task)),
            )])),
            blocked: BTreeMap::from([(target.clone(), "Server unreachable".into())]),
            error: None,
        };

        let remote_project = Project {
            id: "studio/work".into(),
            backend: BackendKind::Remote,
            url: Some("https://studio.example:7485".into()),
            remote_project: Some("work".into()),
            path: None,
            place: None,
            token_env: None,
            source: Some("studio".into()),
            dirs: Vec::new(),
        };
        let mut temp_row = view.read_with(&vcx, |w, _| {
            w.model.project_snapshot("md").unwrap().tasks[0].clone()
        });
        temp_row.project_id = "studio/work".into();
        temp_row.summary.uid = temp_task.uid.as_str().to_owned();
        temp_row.summary.key = cadet_core::TaskKey {
            prefix: "WRK".into(),
            number: 0,
        };
        temp_row.summary.title = "Queued local create".into();
        let temp_ref = TaskRef {
            project_id: "studio/work".into(),
            uid: temp_task.uid.as_str().to_owned(),
            key: temp_row.summary.key.clone(),
        };

        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.model.sources.push(crate::state::SourceState {
                    source: crate::remote::SourceSnapshot {
                        name: "studio".into(),
                        config: Ok(cadet_registry::CadetSource::cadet(
                            "https://studio.example:7485",
                        )),
                        provider_label: Some("Cadet server".into()),
                        account_id: None,
                        completeness: cadet_sources::ListingCompleteness::Complete,
                        capabilities: cadet_core::SourceCapabilities::full(),
                        synced_ms: Some(1000),
                        server_version: None,
                        hidden: Vec::new(),
                        warnings: Vec::new(),
                    },
                    problem: None,
                    warnings: Vec::new(),
                    asking: false,
                    asked_at: None,
                    ask_again: false,
                });
                w.model.snapshot.projects.push(ProjectSnapshot {
                    project: remote_project,
                    config: None,
                    tasks: vec![temp_row],
                    error: None,
                    warnings: Vec::new(),
                    pending_adoption: 0,
                    earliest_pending_since_ms: None,
                    reconciled_clean: true,
                    can_undo: false,
                    lock_busy: false,
                    known_paths: HashSet::new(),
                    db_stamp: None,
                    md_stamp: None,
                    remote: Some(crate::remote::RemoteState {
                        queue: crate::service::TaskQueue::test_ready(target.clone()),
                        outbox_target: Some(target.clone()),
                        names: Default::default(),
                        problem: None,
                        synced_ms: Some(1000),
                        listed: true,
                        storage: None,
                        access: cadet_sources::ProjectAccess::Listed,
                        capabilities: cadet_core::SourceCapabilities::full(),
                        binding: None,
                        token_fingerprint: None,
                    }),
                });
                w.model
                    .pending_changes
                    .stage("studio/work", 1, wait_change.clone(), test_today());
                w.model.sync_status = sync_status.clone();
                w.model.refresh_pending_changes("studio/work");
                cx.notify();
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });

        fn elem_name(n: &serde_json::Value) -> Option<&str> {
            let s = n.get("element_id")?.as_str()?;
            Some(
                s.strip_prefix("Name(\"")
                    .and_then(|r| r.strip_suffix("\")"))
                    .unwrap_or(s),
            )
        }
        fn read_tree(vcx: &mut VisualTestContext) -> serde_json::Value {
            vcx.update(|window, cx| {
                window.refresh();
                let _ = window.draw(cx);
            });
            let raw = vcx
                .update(|window, _| window.debug_a11y_tree_json())
                .unwrap();
            serde_json::from_str(&raw).unwrap()
        }
        fn press(vcx: &mut VisualTestContext, spec: &'static str) {
            let key = Keystroke::parse(spec).unwrap();
            vcx.simulate_event(KeyDownEvent {
                keystroke: key.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            vcx.simulate_event(gpui::KeyUpEvent { keystroke: key });
            vcx.run_until_parked();
        }

        let list_tree = read_tree(&mut vcx);
        let list_nodes = list_tree["nodes"].as_object().unwrap();
        let proj_btn = list_nodes
            .values()
            .find(|n| elem_name(n) == Some("sidebar-project-studio/work"))
            .expect("sidebar remote project button");
        let proj_label = proj_btn["aria"]["label"].as_str().unwrap();
        assert!(
            proj_label.contains("2 changes waiting. Server unreachable"),
            "sidebar project button must announce waiting count and blocked reason: {proj_label}"
        );

        let temp_row_id = format!("task-row-studio/work-{}", temp_task.uid.as_str());
        let temp_row_node = list_nodes
            .values()
            .find(|n| elem_name(n) == Some(temp_row_id.as_str()))
            .expect("temporary task row button");
        let temp_row_label = temp_row_node["aria"]["label"].as_str().unwrap();
        assert!(
            temp_row_label.starts_with("Waiting for a task number, Queued local create")
                && temp_row_label.contains("Saving on this Mac"),
            "task row must announce temporary key and saving status: {temp_row_label}"
        );

        let sync_btn = list_nodes
            .values()
            .find(|n| elem_name(n) == Some("titlebar-sync-status"))
            .expect("titlebar sync status button");
        assert_eq!(sync_btn["aria"]["role"], "Button");
        assert_eq!(sync_btn["aria"]["toggled"], "False");
        assert_eq!(sync_btn["aria"]["label"], "Task sync, 2 sync problems");

        let mut reached_sync = false;
        for _ in 0..40 {
            press(&mut vcx, "tab");
            let t = read_tree(&mut vcx);
            if let Some(fk) = t["gpui_focus"].as_str()
                && elem_name(&t["nodes"][fk]) == Some("titlebar-sync-status")
            {
                reached_sync = true;
                break;
            }
        }
        assert!(reached_sync, "Tab must reach titlebar-sync-status");

        press(&mut vcx, "enter");
        assert!(view.read_with(&vcx, |w, _| w.sync_page_open));

        let sync_tree = read_tree(&mut vcx);
        let sync_nodes = sync_tree["nodes"].as_object().unwrap();
        assert_eq!(
            sync_nodes
                .values()
                .find(|n| elem_name(n) == Some("titlebar-sync-status"))
                .unwrap()["aria"]["toggled"],
            "True"
        );
        assert_eq!(
            sync_nodes
                .values()
                .find(|n| elem_name(n) == Some("sync-page-header"))
                .unwrap()["aria"]["role"],
            "Toolbar"
        );
        let sync_heading = sync_nodes
            .values()
            .find(|n| elem_name(n) == Some("sync-page-heading"))
            .expect("sync heading");
        assert_eq!(sync_heading["aria"]["role"], "Heading");
        assert_eq!(sync_heading["aria"]["level"], 1);
        assert_eq!(sync_heading["aria"]["label"], "Task sync");

        let sync_region = sync_nodes
            .values()
            .find(|n| elem_name(n) == Some("sync-page"))
            .expect("sync region");
        assert_eq!(sync_region["aria"]["role"], "Region");
        assert_eq!(sync_region["aria"]["label"], "Task sync");

        let cards_list = sync_nodes
            .values()
            .find(|n| elem_name(n) == Some("sync-project-cards-0"))
            .expect("sync project cards list");
        assert_eq!(cards_list["aria"]["role"], "List");

        let blocked_status = sync_nodes
            .values()
            .find(|n| elem_name(n) == Some("sync-project-blocked-0"))
            .expect("blocked status");
        assert_eq!(blocked_status["aria"]["role"], "Status");
        assert_eq!(blocked_status["aria"]["value"], "Server unreachable");

        let problem_banner_id = format!("sync-problem-banner-{}", problem_id.as_str());
        assert_eq!(
            sync_nodes
                .values()
                .find(|n| elem_name(n) == Some(problem_banner_id.as_str()))
                .unwrap()["aria"]["role"],
            "Status"
        );
        let cmp_region_id = format!("sync-conflict-{}-comparison", problem_id.as_str());
        let cmp_region = sync_nodes
            .values()
            .find(|n| elem_name(n) == Some(cmp_region_id.as_str()))
            .expect("sync comparison region");
        assert_eq!(cmp_region["aria"]["role"], "Region");
        assert_eq!(cmp_region["aria"]["label"], "Version comparison");
        let server_cmp_id = format!("sync-conflict-{}-field-0-other", problem_id.as_str());
        let server_cmp_val = sync_nodes
            .values()
            .find(|n| elem_name(n) == Some(server_cmp_id.as_str()))
            .expect("sync server comparison cell")["aria"]["value"]
            .as_str()
            .unwrap();
        assert!(
            server_cmp_val.contains("Updated server description"),
            "server comparison cell must expose server description: {server_cmp_val}"
        );
        let copy_mine_id = format!("sync-conflict-{}-copy-mine", problem_id.as_str());
        let copy_other_id = format!("sync-conflict-{}-copy-other", problem_id.as_str());
        assert_eq!(
            sync_nodes
                .values()
                .find(|n| elem_name(n) == Some(copy_mine_id.as_str()))
                .unwrap()["aria"]["label"],
            "Copy your version"
        );
        assert_eq!(
            sync_nodes
                .values()
                .find(|n| elem_name(n) == Some(copy_other_id.as_str()))
                .unwrap()["aria"]["label"],
            "Copy server version"
        );
        let retry_id = format!("sync-retry-{}", problem_id.as_str());
        let retry_label = sync_nodes
            .values()
            .find(|n| elem_name(n) == Some(retry_id.as_str()))
            .unwrap()["aria"]["label"]
            .as_str()
            .unwrap();
        assert!(
            retry_label.starts_with("Use mine for "),
            "retry button must qualify task: {retry_label}"
        );
        let drop_id = format!("sync-drop-{}", problem_id.as_str());
        let mut reached_drop = false;
        for _ in 0..40 {
            press(&mut vcx, "tab");
            let t = read_tree(&mut vcx);
            if let Some(fk) = t["gpui_focus"].as_str()
                && elem_name(&t["nodes"][fk]) == Some(drop_id.as_str())
            {
                reached_drop = true;
                break;
            }
        }
        assert!(reached_drop, "Tab must reach sync-drop button");

        press(&mut vcx, "enter");
        assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
        let drop_modal_tree = read_tree(&mut vcx);
        let drop_fk = drop_modal_tree["gpui_focus"]
            .as_str()
            .expect("drop confirm modal must focus Cancel initially");
        assert_eq!(
            elem_name(&drop_modal_tree["nodes"][drop_fk]),
            Some("sync-cancel-drop")
        );
        assert_eq!(
            drop_modal_tree["nodes"]
                .as_object()
                .unwrap()
                .values()
                .find(|n| elem_name(n) == Some("sync-drop-dialog"))
                .unwrap()["aria"]["role"],
            "Group"
        );
        assert_eq!(
            drop_modal_tree["nodes"]
                .as_object()
                .unwrap()
                .values()
                .find(|n| elem_name(n) == Some("sync-drop-message"))
                .unwrap()["aria"]["value"],
            "This removes your saved change from the list."
        );

        press(&mut vcx, "tab");
        let after_modal_tab = read_tree(&mut vcx);
        let confirm_fk = after_modal_tab["gpui_focus"].as_str().unwrap();
        assert_eq!(
            elem_name(&after_modal_tab["nodes"][confirm_fk]),
            Some("sync-confirm-drop")
        );

        press(&mut vcx, "escape");
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
        let after_cancel = read_tree(&mut vcx);
        let restored_fk = after_cancel["gpui_focus"].as_str().unwrap();
        assert_eq!(
            elem_name(&after_cancel["nodes"][restored_fk]),
            Some(drop_id.as_str()),
            "Escape from drop confirmation must restore focus to sync-drop trigger"
        );

        sync_status.problems = Arc::from([]);
        sync_status.waiting = Arc::from([]);
        sync_status.blocked.clear();
        vcx.update(|_, cx| {
            view.update(cx, |w, cx| {
                w.model.sync_status = sync_status.clone();
                cx.notify();
            });
        });
        vcx.run_until_parked();
        let after_unmount = read_tree(&mut vcx);
        assert!(
            vcx.update(|window, cx| window.focused(cx).is_some()),
            "unmounting a focused sync card button must recover focus inside window"
        );
        assert_eq!(
            after_unmount["nodes"]
                .as_object()
                .unwrap()
                .values()
                .find(|n| elem_name(n) == Some("sync-page-empty"))
                .unwrap()["aria"]["value"],
            "All changes are up to date."
        );

        let mut reached_back = false;
        for _ in 0..20 {
            press(&mut vcx, "tab");
            let t = read_tree(&mut vcx);
            if let Some(fk) = t["gpui_focus"].as_str()
                && elem_name(&t["nodes"][fk]) == Some("sync-back")
            {
                reached_back = true;
                break;
            }
        }
        assert!(
            reached_back,
            "Tab must reach sync-back after unmount recovery"
        );

        press(&mut vcx, "escape");
        assert!(
            view.read_with(&vcx, |w, _| w.sync_page_open),
            "first Escape from focused sync-back returns to root before closing page"
        );
        assert!(vcx.update(|window, cx| view.focus_handle(cx).is_focused(window)));

        press(&mut vcx, "escape");
        assert!(
            view.read_with(&vcx, |w, _| !w.sync_page_open),
            "second Escape on root must close Task sync page from List route"
        );

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.model.select(temp_ref.clone());
                w.open_delete_confirm(Some(temp_ref.clone()), window, cx);
            });
        });
        vcx.run_until_parked();
        let temp_delete_tree = read_tree(&mut vcx);
        let temp_delete_dialog = temp_delete_tree["nodes"]
            .as_object()
            .unwrap()
            .values()
            .find(|n| n["aria"]["role"] == "Dialog")
            .expect("delete confirm dialog for queued task");
        assert_eq!(temp_delete_dialog["aria"]["label"], "Delete task?");
        press(&mut vcx, "escape");
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(temp_ref.clone(), window, cx);
                w.set_sync_page(true, window, cx);
            });
        });
        vcx.run_until_parked();
        let mut reached_detail_sync_back = false;
        for _ in 0..20 {
            press(&mut vcx, "tab");
            let t = read_tree(&mut vcx);
            if let Some(fk) = t["gpui_focus"].as_str()
                && elem_name(&t["nodes"][fk]) == Some("sync-back")
            {
                reached_detail_sync_back = true;
                break;
            }
        }
        assert!(
            reached_detail_sync_back,
            "Tab must reach sync-back when Task sync is opened over Detail"
        );
        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        assert!(
            view.read_with(&vcx, |w, _| w.sync_page_open),
            "first Escape from focused sync-back over Detail must return focus to root before closing page"
        );
        assert!(vcx.update(|window, cx| view.focus_handle(cx).is_focused(window)));

        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        assert!(
            view.read_with(&vcx, |w, _| !w.sync_page_open
                && matches!(w.model.route, Route::Detail(_))),
            "second Escape on root must close Task sync page while staying on Detail route"
        );

        let detail_loading_tree = read_tree(&mut vcx);
        let loading_key = detail_loading_tree["nodes"]
            .as_object()
            .unwrap()
            .values()
            .find(|n| elem_name(n) == Some("detail-loading-key"))
            .expect("detail loading key node");
        assert_eq!(loading_key["aria"]["role"], "Label");
        assert_eq!(loading_key["aria"]["value"], "Waiting for a task number");
    }

    #[gpui::test]
    fn failed_local_detail_load_survives_unrelated_task_move_and_recovers_on_retry(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let parent = svc
            .create_task(
                "db",
                CreateDraft {
                    title: "Plan quarterly release".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap()
            .created;
        let sibling = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Draft release notes".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap()
            .created;
        let move_outcome = svc
            .move_task("md", &sibling.uid, "done", test_today())
            .unwrap();

        let (view, handle, mut vcx) = open_test_window(home, cx);
        vcx.simulate_accessibility_activation();
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.model.workspace_loaded && w.active_requests == 0
            })
        });

        let read_tree = |vcx: &mut VisualTestContext| -> serde_json::Value {
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                window.refresh();
                let _ = window.draw(cx);
            });
            let raw = vcx
                .update(|window, _| window.debug_a11y_tree_json())
                .unwrap();
            serde_json::from_str(&raw).unwrap()
        };
        fn elem_id(node: &serde_json::Value) -> Option<&str> {
            let s = node.get("element_id")?.as_str()?;
            Some(
                s.strip_prefix("Name(\"")
                    .and_then(|r| r.strip_suffix("\")"))
                    .unwrap_or(s),
            )
        }

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(parent.clone(), window, cx);
                let err_gen = w.model.next_detail_gen();
                w.bump_detail_min_gen(err_gen);
                let move_gen = w.model.next_project_gen("md");
                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "db".into(),
                        uid: parent.uid.clone(),
                        generation: err_gen,
                        cached: false,
                        result: Err(ServiceError::Message("database is locked".into())),
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    w.toast.as_ref().map(|t| (t.message.as_str(), t.is_error)),
                    Some(("database is locked", true))
                );
                w.handle_worker_event(
                    WorkerEvent::TaskMoved {
                        project_id: "md".into(),
                        uid: sibling.uid.clone(),
                        generation: move_gen,
                        result: Ok(move_outcome),
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    w.toast.as_ref().map(|t| (t.message.as_str(), t.is_error)),
                    Some(("MD-1 done", false))
                );
                assert!(w.detail_editor.is_none());
                assert_eq!(
                    w.detail_load_error.as_ref().map(|e| (
                        e.project_id.as_str(),
                        e.uid.as_str(),
                        e.message.as_str()
                    )),
                    Some(("db", parent.uid.as_str(), "database is locked"))
                );
            });
        });

        let tree = read_tree(&mut vcx);
        let nodes = tree["nodes"].as_object().unwrap();
        let err_region = nodes
            .values()
            .find(|n| elem_id(n) == Some("detail-load-error"))
            .expect("error region");
        assert_eq!(err_region["aria"]["role"], "Region");
        assert_eq!(err_region["aria"]["label"], "Task load error");
        let err_heading = nodes
            .values()
            .find(|n| elem_id(n) == Some("detail-load-error-heading"))
            .expect("error heading");
        assert_eq!(err_heading["aria"]["role"], "Heading");
        assert_eq!(err_heading["aria"]["label"], "Could not load task");
        let err_msg = nodes
            .values()
            .find(|n| elem_id(n) == Some("detail-load-error-message"))
            .expect("persistent load error message");
        assert_eq!(err_msg["aria"]["role"], "Status");
        assert_eq!(err_msg["aria"]["value"], "database is locked");
        let retry_btn = nodes
            .values()
            .find(|n| elem_id(n) == Some("detail-load-retry-btn"))
            .expect("retry button must be present");
        assert_eq!(retry_btn["aria"]["role"], "Button");
        assert_eq!(retry_btn["aria"]["label"], "Retry loading task");
        assert!(
            nodes
                .values()
                .any(|n| elem_id(n) == Some("detail-back-btn")),
            "back button must remain present"
        );
        assert!(
            nodes
                .values()
                .all(|n| elem_id(n) != Some("detail-loading-status")),
            "loading status must be replaced by the error state"
        );

        let press = |vcx: &mut VisualTestContext, spec: &'static str| {
            let key = Keystroke::parse(spec).unwrap();
            vcx.simulate_event(KeyDownEvent {
                keystroke: key.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            vcx.simulate_event(gpui::KeyUpEvent { keystroke: key });
            vcx.run_until_parked();
        };
        let mut reached_retry = false;
        for _ in 0..25 {
            press(&mut vcx, "tab");
            let t = read_tree(&mut vcx);
            if let Some(fk) = t["gpui_focus"].as_str()
                && elem_id(&t["nodes"][fk]) == Some("detail-load-retry-btn")
            {
                reached_retry = true;
                break;
            }
        }
        assert!(
            reached_retry,
            "Tab must reach detail-load-retry-btn on the failed detail page"
        );
        press(&mut vcx, "enter");
        vcx.read(|cx| {
            assert!(
                view.read(cx).detail_load_error.is_none(),
                "activating Retry via keyboard must clear the error and start reloading"
            );
        });
        assert!(
            vcx.update(|window, cx| view.focus_handle(cx).is_focused(window)),
            "focus must return to the root window when Retry unmounts"
        );
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.active_requests == 0 && w.detail_editor.is_some()
            })
        });
        vcx.read(|cx| {
            let w = view.read(cx);
            assert!(w.detail_load_error.is_none());
            assert!(
                w.detail_editor
                    .as_ref()
                    .is_some_and(|e| e.matches("db", &parent.uid))
            );
        });
        assert!(
            vcx.update(|window, cx| view.focus_handle(cx).is_focused(window)),
            "focus must stay on the root window after the retried detail loads"
        );

        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        vcx.read(|cx| {
            assert_eq!(view.read(cx).model.route, Route::List);
        });
    }

    #[gpui::test]
    fn detail_load_error_respects_generation_target_editor_and_internal_privacy(
        cx: &mut TestAppContext,
    ) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let first = svc
            .create_task(
                "db",
                CreateDraft {
                    title: "First DB task".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap()
            .created;
        let second = svc
            .create_task(
                "md",
                CreateDraft {
                    title: "Second MD task".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap()
            .created;
        let second_detail = svc.load_task_detail("md", &second.uid).unwrap();

        let (view, _handle, mut vcx) = open_test_window(home, cx);
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.model.workspace_loaded && w.active_requests == 0
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(first.clone(), window, cx);
                let stale_gen = w.model.detail_gen;
                let current_gen = w.model.next_detail_gen();
                w.bump_detail_min_gen(current_gen);

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "db".into(),
                        uid: first.uid.clone(),
                        generation: stale_gen,
                        cached: false,
                        result: Err(ServiceError::Message("stale failure".into())),
                    },
                    window,
                    cx,
                );
                assert!(w.detail_load_error.is_none());

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "db".into(),
                        uid: first.uid.clone(),
                        generation: current_gen,
                        cached: true,
                        result: Err(ServiceError::Message("cached failure".into())),
                    },
                    window,
                    cx,
                );
                assert!(w.detail_load_error.is_none());

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: second.uid.clone(),
                        generation: current_gen,
                        cached: false,
                        result: Err(ServiceError::Message("other task failure".into())),
                    },
                    window,
                    cx,
                );
                assert!(w.detail_load_error.is_none());

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "db".into(),
                        uid: first.uid.clone(),
                        generation: current_gen,
                        cached: false,
                        result: Err(ServiceError::Internal {
                            detail: "secret-internal-sqlite-detail".into(),
                            was_write: false,
                            may_be_saved: false,
                        }),
                    },
                    window,
                    cx,
                );
                let err_message = w
                    .detail_load_error
                    .as_ref()
                    .expect("sanitized error saved")
                    .message
                    .clone();
                assert!(err_message.contains("An internal error stopped loading"));
                assert!(!err_message.contains("secret-internal-sqlite-detail"));
                assert_eq!(w.persistent_alerts(), vec![err_message]);

                w.push_detail(second.clone(), window, cx);
                assert!(w.detail_load_error.is_none());
                let second_gen = w.model.detail_gen;
                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "db".into(),
                        uid: first.uid.clone(),
                        generation: current_gen,
                        cached: false,
                        result: Err(ServiceError::Message("late first failure".into())),
                    },
                    window,
                    cx,
                );
                assert!(w.detail_load_error.is_none());

                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: second.uid.clone(),
                        generation: second_gen,
                        cached: false,
                        result: Ok(second_detail),
                    },
                    window,
                    cx,
                );
                let editor = w.detail_editor.as_mut().expect("editor created");
                let title = editor.title_input.clone();
                title.update(cx, |input, cx| input.set_value("Unsaved title", window, cx));
                editor.title_dirty = true;
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });

                let conflict_err_gen = w.model.next_detail_gen();
                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "md".into(),
                        uid: second.uid.clone(),
                        generation: conflict_err_gen,
                        cached: false,
                        result: Err(ServiceError::Message("reload failed".into())),
                    },
                    window,
                    cx,
                );
                assert!(w.detail_load_error.is_none());
                let editor = w.detail_editor.as_ref().expect("editor preserved");
                assert!(editor.title_dirty);
                assert_eq!(editor.title_input.read(cx).value(), "Unsaved title");
                assert_eq!(editor.conflict_load_error.as_deref(), Some("reload failed"));
            });
        });
    }

    #[gpui::test]
    fn failed_local_detail_load_escape_navigates_back_and_clears_error(cx: &mut TestAppContext) {
        let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
        let svc = CadetService::new(home.clone());
        let task = svc
            .create_task(
                "db",
                CreateDraft {
                    title: "Blocked task".into(),
                    ..Default::default()
                },
                test_today(),
            )
            .unwrap()
            .created;

        let (view, handle, mut vcx) = open_test_window(home, cx);
        vcx.simulate_accessibility_activation();
        wait_until(&mut vcx, Duration::from_secs(5), |cx| {
            view.read_with(cx, |w, _| {
                w.model.workspace_loaded && w.active_requests == 0
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |w, cx| {
                w.push_detail(task.clone(), window, cx);
                let err_gen = w.model.next_detail_gen();
                w.bump_detail_min_gen(err_gen);
                w.handle_worker_event(
                    WorkerEvent::DetailLoaded {
                        project_id: "db".into(),
                        uid: task.uid.clone(),
                        generation: err_gen,
                        cached: false,
                        result: Err(ServiceError::Message("disk read error".into())),
                    },
                    window,
                    cx,
                );
                assert!(w.detail_load_error.is_some());
            });
        });

        vcx.dispatch_keystroke(handle, Keystroke::parse("escape").unwrap());
        vcx.run_until_parked();
        vcx.read(|cx| {
            let w = view.read(cx);
            assert_eq!(w.model.route, Route::List);
            assert!(w.detail_load_error.is_none());
        });
    }
}
