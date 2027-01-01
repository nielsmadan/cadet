use super::{CadetWindow, ProjectSnapshot, ServiceError, WorkerCommand, WorkerEnqueue};
use crate::service::{QueuedMutation, TagChange, TaskQueue, TaskRef};
use crate::task_changes;
use crate::task_sync::{RetryTargets, SyncEvent};
use crate::theme::CadetPalette;
use crate::views::a11y::{accessible_label_node, is_cadet_control_context, live_alert};
use crate::views::triage::{CloseSlot, OwnedDialogSpec, open_owned_dialog};
use crate::worker::CommandReply;
use cadet_app::outbox::{ChangeId, OutboxProject, ProblemResolution};
use cadet_core::Capability;
use gpui::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, Role, StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window,
    prelude::FluentBuilder as _, px,
};
use gpui_component::WindowExt as _;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_shortcutkit::GpuiShortcutRegistry;
use std::{cell::RefCell, rc::Rc};

struct HoldReasonDialogView {
    reason: Entity<InputState>,
    error: Option<String>,
    task: TaskRef,
    palette: CadetPalette,
    close: CloseSlot,
    weak: WeakEntity<CadetWindow>,
    _sub: Subscription,
}

impl HoldReasonDialogView {
    fn new(
        registry: Entity<GpuiShortcutRegistry>,
        task: TaskRef,
        palette: CadetPalette,
        close: CloseSlot,
        weak: WeakEntity<CadetWindow>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let reason =
            cx.new(|cx| InputState::new(window, cx).placeholder("Reason for blocking this task"));
        let sub = cx.subscribe_in(
            &reason,
            window,
            move |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Focus => {
                    let window_id = window.window_handle().window_id();
                    registry.update(cx, |reg, _| reg.interrupt(window_id));
                }
                InputEvent::Change => {
                    if this.error.take().is_some() {
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { .. } => {
                    this.submit(window, cx);
                }
                InputEvent::Blur => {}
            },
        );
        Self {
            reason,
            error: None,
            task,
            palette,
            close,
            weak,
            _sub: sub,
        }
    }

    fn cancel(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
        let _ = self.weak.update(cx, |view, cx| {
            if !window.has_active_dialog(cx) {
                view.dialog_was_open = false;
                view.restore_keyboard_focus(window, cx);
            }
        });
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.reason.read(cx).value().trim().to_owned();
        if text.is_empty() {
            self.error = Some("Enter a reason for blocking this task.".into());
            self.reason
                .update(cx, |reason, cx| reason.focus(window, cx));
            cx.notify();
            return;
        }
        let changes = cadet_app::TaskChanges {
            state: Some("blocked".into()),
            fields: [(
                "hold_reason".into(),
                Some(cadet_core::FieldValue::Str(text)),
            )]
            .into(),
            ..Default::default()
        };
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
        let task = self.task.clone();
        let _ = self.weak.update(cx, |view, cx| {
            if !window.has_active_dialog(cx) {
                view.dialog_was_open = false;
                view.restore_keyboard_focus(window, cx);
            }
            view.change_task(task, changes, TagChange::default(), cx);
        });
    }
}

impl Render for HoldReasonDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let weak_keys = cx.weak_entity();
        let weak_cancel = cx.weak_entity();
        let weak_submit = cx.weak_entity();
        gpui_component::v_flex()
            .id("hold-reason-dialog")
            .role(Role::Group)
            .aria_label("Why is this task blocked?")
            .p(px(12.))
            .gap(px(12.))
            .on_key_down(move |event, window, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    let _ = weak_keys.update(cx, |this, cx| this.cancel(window, cx));
                    cx.stop_propagation();
                }
            })
            .child(Input::new(&self.reason).aria_label("Reason for blocking this task"))
            .when_some(self.error.clone(), |el, error| {
                el.child(
                    live_alert("hold-reason-error", error)
                        .text_size(px(12.))
                        .text_color(palette.danger),
                )
            })
            .child(
                gpui_component::h_flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(crate::views::sync::action(
                        "hold-reason-cancel",
                        "Cancel",
                        &palette,
                        move |window, cx| {
                            let _ = weak_cancel.update(cx, |this, cx| this.cancel(window, cx));
                        },
                    ))
                    .child(crate::views::sync::action(
                        "hold-reason-save",
                        "Move to blocked",
                        &palette,
                        move |window, cx| {
                            let _ = weak_submit.update(cx, |this, cx| this.submit(window, cx));
                        },
                    )),
            )
    }
}

impl CadetWindow {
    pub(crate) fn refresh_source_now(&mut self, source: &str, cx: &mut Context<Self>) {
        self.task_sync
            .try_now(RetryTargets::Source(source.to_owned()));
        self.request_refresh_source(source, cx);
    }

    pub(crate) fn refresh_project_now(&mut self, project_id: &str, cx: &mut Context<Self>) {
        if self.is_remote(project_id) {
            self.task_sync
                .try_now(RetryTargets::ClientProject(project_id.to_owned()));
        }
        self.request_refresh_project(project_id, cx);
    }

    fn sync_drop_matches_shown(&self, id: &ChangeId, shown: Option<&cadet_core::Task>) -> bool {
        let is_use_mine = self.model.sync_status.problems.iter().any(|problem| {
            problem.id == *id && problem.retry_action == Some(ProblemResolution::UseMine)
        });
        if !is_use_mine {
            return true;
        }
        match (self.model.sync_status.server_values.get(id), shown) {
            (Some(Ok(Some(task))), Some(expected)) => task == expected,
            (Some(Ok(None)), None) => true,
            _ => false,
        }
    }

    pub(crate) fn confirm_sync_drop(
        &mut self,
        project: OutboxProject,
        id: ChangeId,
        shown: Option<Box<cadet_core::Task>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.sync_drop_matches_shown(&id, shown.as_deref()) {
            self.show_toast(
                "The server version has not been shown yet; reload the comparison first.",
                true,
                cx,
            );
            return;
        }
        self.snapshot_page_focus(window, cx);
        let close: CloseSlot = Rc::new(RefCell::new(None));
        let actions = close.clone();
        let weak = cx.weak_entity();
        let palette = self.palette;
        let cancel_focus = cx.focus_handle();
        let initial_cancel = cancel_focus.clone();
        let (_, dismiss) = open_owned_dialog(
            self.shortcuts.registry.clone(),
            OwnedDialogSpec {
                title: "Drop this change?".into(),
                width: 410.,
                initial_focus: Rc::new(move |window, cx| {
                    initial_cancel.focus(window, cx);
                }),
                body: Rc::new(move |_, _| {
                    let cancel = actions.clone();
                    let cancel_weak = weak.clone();
                    let confirm = actions.clone();
                    let (project, id, shown, weak) =
                        (project.clone(), id.clone(), shown.clone(), weak.clone());
                    let cancel_focus = cancel_focus.clone();
                    gpui_component::v_flex()
                        .id("sync-drop-dialog")
                        .role(Role::Group)
                        .aria_label("Drop this change?")
                        .gap(px(14.))
                        .p(px(12.))
                        .text_size(px(13.))
                        .child(accessible_label_node(
                            "sync-drop-message",
                            "This removes your saved change from the list.",
                        ))
                        .child(
                            gpui_component::h_flex()
                                .justify_end()
                                .gap(px(8.))
                                .child(crate::views::sync::action_with_focus(
                                    "sync-cancel-drop",
                                    "Cancel",
                                    &cancel_focus,
                                    &palette,
                                    move |window, cx| {
                                        if let Some(close) = cancel.borrow().clone() {
                                            close(window, cx);
                                        }
                                        let _ = cancel_weak.update(cx, |view, cx| {
                                            if !window.has_active_dialog(cx) {
                                                view.dialog_was_open = false;
                                                view.restore_keyboard_focus(window, cx);
                                            }
                                        });
                                    },
                                ))
                                .child(crate::views::sync::action(
                                    "sync-confirm-drop",
                                    "Drop change",
                                    &palette,
                                    move |window, cx| {
                                        if let Some(close) = confirm.borrow().clone() {
                                            close(window, cx);
                                        }
                                        let _ = weak.update(cx, |view, cx| {
                                            let dropped = view.resolve_sync_drop(
                                                project.clone(),
                                                id.clone(),
                                                shown.clone(),
                                                cx,
                                            );
                                            if !window.has_active_dialog(cx) {
                                                view.dialog_was_open = false;
                                                if dropped {
                                                    view.focus_handle.focus(window, cx);
                                                    view.remember_root_focus();
                                                } else {
                                                    view.restore_keyboard_focus(window, cx);
                                                }
                                            }
                                        });
                                    },
                                )),
                        )
                        .into_any_element()
                }),
                on_dismiss: None,
            },
            window,
            cx,
        );
        *close.borrow_mut() = Some(dismiss);
    }

    fn resolve_sync_drop(
        &mut self,
        project: OutboxProject,
        id: ChangeId,
        shown: Option<Box<cadet_core::Task>>,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.sync_drop_matches_shown(&id, shown.as_deref()) {
            self.show_toast(
                "The server version changed while this dialog was open; review it before dropping.",
                true,
                cx,
            );
            return false;
        }
        self.resolve_sync_problem(project, id, ProblemResolution::Drop, None, cx);
        true
    }

    pub(super) fn ask_for_hold_reason(
        &mut self,
        task: &TaskRef,
        state: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if state != "blocked" {
            return false;
        }
        let Some(project) = self.model.project_snapshot(&task.project_id) else {
            return false;
        };
        if !project
            .config
            .as_ref()
            .is_some_and(|cfg| cfg.require_hold_reason)
        {
            return false;
        }
        let Some(row) = self.model.detail_row(task) else {
            return false;
        };
        if row.summary.state == state
            || matches!(row.summary.fields.get("hold_reason"), Some(cadet_core::FieldValue::Str(reason)) if !reason.trim().is_empty())
        {
            return false;
        }
        let task = task.clone();
        let (handle, weak) = (self.window_handle, cx.weak_entity());
        let (registry, palette) = (self.shortcuts.registry.clone(), self.palette);
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let _ = weak.update(cx, |view, cx| view.snapshot_page_focus(window, cx));
                let close: CloseSlot = Rc::new(RefCell::new(None));
                let view = cx.new(|cx| {
                    HoldReasonDialogView::new(
                        registry.clone(),
                        task,
                        palette,
                        close.clone(),
                        weak,
                        window,
                        cx,
                    )
                });
                let focus_input = view.read(cx).reason.clone();
                let render_view = view.clone();
                let (_, dismiss) = open_owned_dialog(
                    registry,
                    OwnedDialogSpec {
                        title: "Why is this task blocked?".into(),
                        width: 410.,
                        initial_focus: Rc::new(move |window, cx| {
                            focus_input.update(cx, |reason, cx| reason.focus(window, cx))
                        }),
                        body: Rc::new(move |_, _| render_view.clone().into_any_element()),
                        on_dismiss: None,
                    },
                    window,
                    cx,
                );
                *close.borrow_mut() = Some(dismiss);
            });
        });
        true
    }

    pub(crate) fn set_sync_page(
        &mut self,
        opened: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_page_open = opened;
        if !window.has_active_dialog(cx) {
            self.focus_handle.focus(window, cx);
            self.remember_root_focus();
        }
        cx.notify();
    }

    pub(crate) fn try_sync_project(&mut self, project: OutboxProject, cx: &mut Context<Self>) {
        let id = cadet_sources::outbox::client_project_id(&project);
        if self
            .model
            .project_snapshot(&id)
            .and_then(|p| p.outbox_target())
            .is_some_and(|target| target == project)
        {
            self.request_refresh_project(&id, cx);
        }
        self.task_sync.try_now(RetryTargets::Project(project));
        cx.notify();
    }

    pub(crate) fn restore_root_focus_after_control(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !window.has_active_dialog(cx) {
            self.focus_handle.focus(window, cx);
            self.remember_root_focus();
        }
    }

    pub(crate) fn retry_sync_comparison(
        &mut self,
        project: OutboxProject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_control = is_cadet_control_context(window);
        let id = cadet_sources::outbox::client_project_id(&project);
        if self
            .model
            .project_snapshot(&id)
            .and_then(|p| p.outbox_target())
            .is_some_and(|target| target == project)
        {
            self.request_refresh_project(&id, cx);
        }
        self.task_sync.refresh_comparisons();
        if was_control {
            self.restore_root_focus_after_control(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn resolve_sync_problem(
        &mut self,
        project: OutboxProject,
        id: ChangeId,
        action: ProblemResolution,
        shown: Option<Box<cadet_core::Task>>,
        cx: &mut Context<Self>,
    ) {
        self.task_sync.resolve(project, id, action, shown);
        cx.notify();
    }

    pub(crate) fn take_back_sync_change(
        &mut self,
        project: OutboxProject,
        id: ChangeId,
        cx: &mut Context<Self>,
    ) {
        self.task_sync.take_back(project, id);
        cx.notify();
    }

    pub(super) fn queue_enabled(&self, project_id: &str) -> bool {
        self.model
            .project_snapshot(project_id)
            .is_some_and(|project| project.outbox_target().is_some())
    }

    pub(super) fn send_task_change(
        &mut self,
        mut command: WorkerCommand,
        cx: &mut Context<Self>,
    ) -> WorkerEnqueue {
        let project_id = command
            .project_id()
            .expect("a task change has a project")
            .to_owned();
        let editor_matches = self
            .detail_editor
            .as_ref()
            .is_some_and(|editor| match &command {
                WorkerCommand::UpdateTask { uid, .. } => editor.matches(&project_id, uid),
                command => command
                    .changed_task()
                    .is_some_and(|(project, uid)| editor.matches(&project, &uid)),
            });
        let unread_target = self
            .detail_editor
            .as_ref()
            .filter(|_| editor_matches)
            .zip(self.model.project_snapshot(&project_id))
            .and_then(|(editor, current)| editor.detail.unread_target(current))
            .cloned();
        if editor_matches
            && unread_target.is_none()
            && let Some(editor) = &self.detail_editor
            && (self.is_remote(&project_id)
                || editor.detail.project.backend == cadet_registry::BackendKind::Remote)
            && self
                .model
                .project_snapshot(&project_id)
                .is_some_and(|current| !editor.detail.matches_snapshot(current))
        {
            return self.rejected_change(&command, ServiceError::TaskTargetChanged, cx);
        }
        let generation =
            task_changes::generation(&command).expect("a task change has a generation");
        let today = self.today();
        let queued = self.queue_enabled(&project_id);
        let direct_target = (!queued)
            .then(|| {
                if editor_matches && let Some(editor) = &self.detail_editor {
                    return Some((
                        editor.detail.project.clone(),
                        editor.detail.binding.clone(),
                        editor.detail.token_fingerprint,
                    ));
                }
                self.model.project_snapshot(&project_id).map(|p| {
                    (
                        p.project.clone(),
                        p.binding().map(str::to_owned),
                        p.token_fingerprint(),
                    )
                })
            })
            .flatten();
        if !queued && self.is_remote(&project_id) {
            return self.send_worker(bound_direct_change(command, direct_target, unread_target));
        }
        let editor_base = if queued
            && let WorkerCommand::UpdateTask {
                uid,
                expected_revision,
                ..
            } = &command
        {
            let detail = self
                .detail_editor
                .as_ref()
                .filter(|editor| editor.matches(&project_id, uid))
                .and_then(|editor| {
                    if &editor.detail.revision == expected_revision {
                        Some(&editor.detail)
                    } else {
                        editor
                            .conflict
                            .as_ref()?
                            .latest_detail
                            .as_ref()
                            .filter(|detail| &detail.revision == expected_revision)
                    }
                });
            let Some(detail) = detail else {
                let error = ServiceError::RevisionConflict {
                    project_id,
                    uid: uid.clone(),
                };
                return self.rejected_change(&command, error, cx);
            };
            Some(detail.task.clone())
        } else {
            None
        };
        let change = match task_changes::prepare(
            &self.model,
            &mut command,
            editor_base,
            today,
            jiff::Timestamp::now(),
        ) {
            Ok(Some(change)) => change,
            Ok(None) if !queued => {
                return self.send_worker(bound_direct_change(command, direct_target, None));
            }
            Ok(None) => return self.rejected_change(&command, ServiceError::TaskGone, cx),
            Err(error) => return self.rejected_change(&command, error, cx),
        };
        let target = if queued {
            let snapshot = self
                .model
                .project_snapshot(&project_id)
                .expect("known project");
            if !snapshot
                .remote
                .as_ref()
                .is_some_and(|remote| remote.capabilities.supports(Capability::Outbox))
            {
                return self.rejected_change(
                    &command,
                    ServiceError::Message(format!(
                        "project `{project_id}` does not support queued task changes"
                    )),
                    cx,
                );
            }
            match snapshot
                .remote
                .as_ref()
                .and_then(|remote| remote.queue.target())
                .cloned()
            {
                Some(target)
                    if !editor_matches
                        || self
                            .detail_editor
                            .as_ref()
                            .and_then(|editor| editor.detail.outbox_target.as_ref())
                            .is_none_or(|expected| expected == &target) =>
                {
                    Some(target)
                }
                _ => {
                    return self.rejected_change(&command, ServiceError::TaskTargetChanged, cx);
                }
            }
        } else {
            None
        };
        let selected = self.model.selected_task().cloned();
        self.model
            .pending_changes
            .stage(&project_id, generation, change.clone(), today);
        self.model.refresh_pending_changes(&project_id);
        if self.model.selected_task() != selected.as_ref() {
            self.scroll_selection_into_view();
        }
        let command = if let Some(target) = target {
            let snapshot_fp = self
                .model
                .project_snapshot(&project_id)
                .and_then(|p| p.token_fingerprint());
            let (expected_binding, expected_token_fingerprint) =
                if editor_matches && let Some(editor) = &self.detail_editor {
                    let verified_same_identity = !target.is_legacy_endpoint()
                        && editor.detail.outbox_target.as_ref() == Some(&target);
                    (
                        editor.detail.binding.clone(),
                        if verified_same_identity {
                            snapshot_fp.or(editor.detail.token_fingerprint)
                        } else {
                            editor.detail.token_fingerprint
                        },
                    )
                } else {
                    self.model
                        .project_snapshot(&project_id)
                        .map(|p| (p.binding().map(str::to_owned), p.token_fingerprint()))
                        .unwrap_or((None, None))
                };
            let preview = self
                .model
                .pending_changes
                .preview(&project_id)
                .expect("a staged change has a project preview");
            WorkerCommand::StoreTaskChange(Box::new(QueuedMutation {
                command,
                target,
                expected_binding,
                expected_token_fingerprint,
                change,
                preview,
                today,
            }))
        } else {
            bound_direct_change(command, direct_target, None)
        };
        let status = self.send_worker(command);
        if status == WorkerEnqueue::Shutdown {
            self.model.pending_changes.finish(&project_id, generation);
            self.model.refresh_pending_changes(&project_id);
            self.show_toast(
                "The window is closing. This change could not be saved.",
                true,
                cx,
            );
        }
        status
    }

    fn rejected_change(
        &mut self,
        command: &WorkerCommand,
        error: ServiceError,
        cx: &mut Context<Self>,
    ) -> WorkerEnqueue {
        let event = CommandReply::from_command(command)
            .into_service_error(error)
            .expect("a task change has a reply");
        self.active_requests += 1;
        self.unanswered_writes
            .push(command.project_id().map(str::to_owned));
        self.unanswered_changes.extend(command.changed_task());
        let handle = self.window_handle;
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let _ = weak.update(cx, |this, cx| this.handle_worker_event(event, window, cx));
            });
        });
        WorkerEnqueue::Enqueued
    }

    pub(super) fn handle_sync_event(
        &mut self,
        event: SyncEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SyncEvent::Error(error) => self.show_toast(error, true, cx),
            SyncEvent::Warning(project, message) => {
                let label = cadet_sources::outbox::client_project_id(&project);
                self.push_persistent_alert(format!("{label}. {message}"), cx);
            }
            SyncEvent::Status { status, projects } => {
                self.model.sync_status = status;
                self.invalidate_stale_remote_undo_dialog(window, cx);
                let ids: Vec<_> = self
                    .model
                    .projects()
                    .filter_map(|project| {
                        let matched = match project.outbox_target() {
                            Some(target) => projects.contains(&target),
                            None => projects.iter().any(|target| {
                                cadet_sources::outbox::client_project_id(target)
                                    == project.project.id
                            }),
                        };
                        matched.then(|| project.project.id.clone())
                    })
                    .collect();
                for project_id in ids {
                    let today = self.today();
                    self.send_worker(WorkerCommand::ReadQueuedProject { project_id, today });
                }
                cx.notify();
            }
        }
    }

    pub(super) fn note_sync_compatibility(
        &mut self,
        snapshot: &ProjectSnapshot,
        cx: &mut Context<Self>,
    ) {
        let Some(remote) = &snapshot.remote else {
            return;
        };
        if !matches!(remote.queue, TaskQueue::Unsupported) || remote.capabilities.is_read_only() {
            return;
        }
        let project = &snapshot.project;
        let key = project.source.clone().unwrap_or_else(|| project.id.clone());
        if self.sync_compatibility_notices.insert(key) {
            self.show_toast(
                format!("{} requires a connection to save changes. The server does not support background saving.", snapshot.display_name()),
                false,
                cx,
            );
        }
    }
}

fn bound_direct_change(
    command: WorkerCommand,
    target: Option<(
        cadet_registry::Project,
        Option<String>,
        Option<cadet_sources::TokenFingerprint>,
    )>,
    expected_outbox: Option<OutboxProject>,
) -> WorkerCommand {
    match target {
        Some((project, expected_binding, expected_token_fingerprint)) => {
            WorkerCommand::SaveTaskChange {
                command: Box::new(command),
                project: Box::new(project),
                expected_binding,
                expected_token_fingerprint,
                expected_outbox,
            }
        }
        None => command,
    }
}
