use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;

use cadet_app::parse_tag;
use cadet_core::{Priority, ProjectConfig, resolve_due};
use cadet_registry::BackendKind;
use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Role,
    StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::dialog::DialogId;
use gpui_component::input::{Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_component::{Icon, IconName, WindowExt as _, h_flex, v_flex};
use gpui_shortcutkit::{GpuiShortcutRegistry, WindowKeyboardOwnership};

use crate::service::{ChooseTerminalQuestion, TagChange, TaskRow};
use crate::theme::CadetPalette;
use crate::views::a11y::{
    CADET_CONTROL_CONTEXT, accessible_button, accessible_checkbox, accessible_heading,
    accessible_label_node, accessible_primary_button, focus_ring, interactive_control, live_alert,
    live_status,
};
use crate::views::glyphs::{
    StatusCategory, priority_icon, priority_label, state_status_category, status_glyph, svg_icon,
};

pub(crate) type CloseDialogFn = Rc<dyn Fn(&mut Window, &mut App)>;
pub(crate) type CloseSlot = Rc<RefCell<Option<CloseDialogFn>>>;
type PickerCallback<T> = Rc<dyn Fn(T, &mut Window, &mut App)>;
pub(crate) type DialogBodyFn = Rc<dyn Fn(&mut Window, &mut App) -> gpui::AnyElement>;
pub(crate) type DismissDialogFn = Rc<dyn Fn(&mut App)>;
pub(crate) type MayCloseFn = Rc<dyn Fn(&mut Window, &mut App) -> bool>;
type DeleteConfirmFn = Rc<dyn Fn(WeakEntity<DeleteConfirmView>, &mut Window, &mut App)>;

pub struct TriageContext {
    pub registry: Entity<GpuiShortcutRegistry>,
    pub palette: CadetPalette,
}

pub(crate) struct OwnedDialogSpec {
    pub(crate) title: String,
    pub(crate) width: f32,
    pub(crate) initial_focus: CloseDialogFn,
    pub(crate) body: DialogBodyFn,
    pub(crate) on_dismiss: Option<DismissDialogFn>,
}

pub(crate) fn open_owned_dialog(
    registry: Entity<GpuiShortcutRegistry>,
    spec: OwnedDialogSpec,
    window: &mut Window,
    cx: &mut App,
) -> (DialogId, CloseDialogFn) {
    open_guarded_dialog(registry, spec, Rc::new(|_, _| true), window, cx)
}

// `may_close` has a say when the user presses Escape, the close button or beside the dialog.
pub(crate) fn open_guarded_dialog(
    registry: Entity<GpuiShortcutRegistry>,
    spec: OwnedDialogSpec,
    may_close: MayCloseFn,
    window: &mut Window,
    cx: &mut App,
) -> (DialogId, CloseDialogFn) {
    let window_id = window.window_handle().window_id();
    let ownership: Rc<RefCell<Option<WindowKeyboardOwnership>>> =
        Rc::new(RefCell::new(Some(registry.update(cx, |reg, cx| {
            reg.acquire_keyboard_ownership(window_id, cx)
        }))));
    let dialog_slot: Rc<Cell<Option<DialogId>>> = Rc::new(Cell::new(None));
    let focus_once = Rc::new(Cell::new(true));

    let on_dismiss: Rc<RefCell<Option<DismissDialogFn>>> = Rc::new(RefCell::new(spec.on_dismiss));
    let on_cancel_ownership = Rc::clone(&ownership);
    let on_close_ownership = Rc::clone(&ownership);
    let on_cancel_dismiss = Rc::clone(&on_dismiss);
    let on_close_dismiss = Rc::clone(&on_dismiss);
    let close_dismiss = on_dismiss;
    let initial_focus = spec.initial_focus;
    let body = spec.body;
    let title = spec.title;
    let width = spec.width;

    let dialog_id = window.open_dialog(cx, move |dialog, window, cx| {
        if focus_once.replace(false) {
            initial_focus(window, cx);
        }
        let cancel_guard = Rc::clone(&on_cancel_ownership);
        let close_guard = Rc::clone(&on_close_ownership);
        let cancel_dismiss = Rc::clone(&on_cancel_dismiss);
        let close_dismiss = Rc::clone(&on_close_dismiss);
        let may_close = Rc::clone(&may_close);
        dialog
            .title(title.clone())
            .w(px(width))
            .close_button(true)
            .overlay_closable(true)
            .keyboard(true)
            .on_ok(|_, _, _| false)
            .on_cancel(move |_, window, cx| {
                if !may_close(window, cx) {
                    return false;
                }
                if let Some(guard) = cancel_guard.borrow_mut().take() {
                    guard.release(cx);
                }
                if let Some(cb) = cancel_dismiss.borrow_mut().take() {
                    cb(cx);
                }
                true
            })
            .on_close(move |_, _, cx| {
                if let Some(guard) = close_guard.borrow_mut().take() {
                    guard.release(cx);
                }
                if let Some(cb) = close_dismiss.borrow_mut().take() {
                    cb(cx);
                }
            })
            .child(body(window, cx))
    });
    dialog_slot.set(Some(dialog_id));

    let close_ownership = Rc::clone(&ownership);
    let close_slot = Rc::clone(&dialog_slot);
    let close_fn: CloseDialogFn = Rc::new(move |window, cx| {
        if let Some(guard) = close_ownership.borrow_mut().take() {
            guard.release(cx);
        }
        if let Some(cb) = close_dismiss.borrow_mut().take() {
            cb(cx);
        }
        if let Some(id) = close_slot.take() {
            window.close_dialog_by_id(id, cx);
        }
    });

    (dialog_id, close_fn)
}

pub fn open_state_picker(
    ctx: TriageContext,
    row: TaskRow,
    cfg: Option<ProjectConfig>,
    allowed: Vec<String>,
    on_pick: impl Fn(String, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    let close_slot: CloseSlot = Rc::new(RefCell::new(None));
    let view = cx.new(|cx| {
        StatePickerView::new(
            crate::task_changes::task_number_label(&row.summary.key),
            row.summary.state,
            cfg,
            allowed,
            ctx.palette,
            Rc::clone(&close_slot),
            Rc::new(on_pick),
            cx,
        )
    });
    let focus_view = view.clone();
    let render_view = view.clone();
    let title = if row.summary.key.number == 0 {
        "Set State".into()
    } else {
        format!("Set State · {}", row.summary.key)
    };
    let (dialog_id, close_fn) = open_owned_dialog(
        ctx.registry,
        OwnedDialogSpec {
            title,
            width: 360.,
            initial_focus: Rc::new(move |window, cx| focus_view.focus_handle(cx).focus(window, cx)),
            body: Rc::new(move |_, _| div().w_full().child(render_view.clone()).into_any_element()),
            on_dismiss: None,
        },
        window,
        cx,
    );
    *close_slot.borrow_mut() = Some(close_fn);
    dialog_id
}

pub struct StatePickerView {
    key_label: String,
    current_state: String,
    cfg: Option<ProjectConfig>,
    options: Vec<String>,
    selected: usize,
    palette: CadetPalette,
    close: CloseSlot,
    on_pick: PickerCallback<String>,
    focus_handle: FocusHandle,
}

impl StatePickerView {
    #[allow(clippy::too_many_arguments)]
    fn new(
        key_label: String,
        current_state: String,
        cfg: Option<ProjectConfig>,
        options: Vec<String>,
        palette: CadetPalette,
        close: CloseSlot,
        on_pick: PickerCallback<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let selected = options
            .iter()
            .position(|s| s == &current_state)
            .unwrap_or(0);
        Self {
            key_label,
            current_state,
            cfg,
            options,
            selected,
            palette,
            close,
            on_pick,
            focus_handle: cx.focus_handle(),
        }
    }

    fn confirm(&self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.options.get(idx).cloned() else {
            return;
        };
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
        (self.on_pick)(target, window, cx);
    }

    fn cancel(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
    }
}

impl Focusable for StatePickerView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for StatePickerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let weak = cx.weak_entity();
        let list_focused = self.focus_handle.is_focused(window);
        let len = self.options.len();
        let key_aria = if self.key_label == "◇" {
            "this task"
        } else {
            self.key_label.as_str()
        };
        v_flex()
            .id("triage-state-picker")
            .role(Role::ListBox)
            .aria_label(format!("States for {key_aria}"))
            .aria_size_of_set(len)
            .track_focus(&self.focus_handle)
            .w_full()
            .p(px(12.))
            .gap(px(4.))
            .on_key_down(move |event, window, cx| {
                let key = event.keystroke.key.as_str();
                if event.keystroke.modifiers.modified() {
                    return;
                }
                let _ = weak.update(cx, |this, cx| match key {
                    "j" | "down" => {
                        if !this.options.is_empty() {
                            this.selected = (this.selected + 1).min(this.options.len() - 1);
                            if !this.focus_handle.is_focused(window) {
                                this.focus_handle.focus(window, cx);
                            }
                            cx.notify();
                        }
                        cx.stop_propagation();
                    }
                    "k" | "up" => {
                        this.selected = this.selected.saturating_sub(1);
                        if !this.focus_handle.is_focused(window) {
                            this.focus_handle.focus(window, cx);
                        }
                        cx.notify();
                        cx.stop_propagation();
                    }
                    "enter" | "space" => {
                        if this.focus_handle.is_focused(window) && !window.default_prevented() {
                            this.confirm(this.selected, window, cx);
                            cx.stop_propagation();
                        }
                    }
                    "escape" => {
                        this.cancel(window, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                });
            })
            .when(self.options.is_empty(), |el| {
                el.child(
                    live_status(
                        "state-picker-empty",
                        format!(
                            "No transitions are allowed from `{}` for {} in project.toml.",
                            self.current_state, key_aria
                        ),
                    )
                    .p(px(12.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(palette.warning.alpha(0.4))
                    .bg(palette.warning.alpha(0.08))
                    .text_size(px(12.))
                    .text_color(palette.text_primary),
                )
            })
            .children(self.options.iter().enumerate().map(|(idx, state)| {
                let is_selected = idx == self.selected;
                let is_current = state == &self.current_state;
                let category = state_status_category(state, false, self.cfg.as_ref());
                let weak_click = cx.weak_entity();
                let option_label = if is_current {
                    format!("{state}, current")
                } else {
                    state.clone()
                };
                interactive_control(
                    h_flex()
                        .id(format!("state-opt-{idx}-{state}"))
                        .debug_selector({
                            let state = state.clone();
                            move || format!("state-opt-{state}")
                        }),
                    Role::ListBoxOption,
                    option_label,
                    true,
                    focus_ring(palette.accent),
                    move |_, window, cx| {
                        let _ = weak_click.update(cx, |this, cx| {
                            this.confirm(idx, window, cx);
                        });
                    },
                )
                .aria_selected(is_selected)
                .aria_position_in_set(idx)
                .when(is_selected && list_focused, |el| {
                    el.aria_active_descendant()
                })
                .h(px(32.))
                .w_full()
                .px(px(10.))
                .gap(px(8.))
                .items_center()
                .rounded(px(6.))
                .bg(if is_selected {
                    palette.surface_selected
                } else {
                    palette.surface_elevated
                })
                .hover(|s| s.bg(palette.surface_hover))
                .child(status_glyph(category, &palette, 14.))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(13.))
                        .font_weight(if is_selected {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(palette.text_primary)
                        .child(state.clone()),
                )
                .when(is_current, |el| {
                    el.child(
                        div()
                            .text_size(px(11.))
                            .text_color(palette.text_muted)
                            .child("Current"),
                    )
                })
            }))
    }
}

fn terminal_picker_labels(key: &cadet_core::TaskKey) -> (String, String) {
    if key.number == 0 {
        ("Complete task".into(), "this task".into())
    } else {
        let label = key.to_string();
        (format!("Complete · {label}"), label)
    }
}

pub fn open_terminal_state_picker(
    ctx: TriageContext,
    question: ChooseTerminalQuestion,
    on_pick: impl Fn(String, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    let close_slot: CloseSlot = Rc::new(RefCell::new(None));
    let (title, key_label) = terminal_picker_labels(&question.task.key);
    let view = cx.new(|cx| {
        TerminalStatePickerView::new(
            key_label,
            question.current_state,
            question.states,
            ctx.palette,
            Rc::clone(&close_slot),
            Rc::new(on_pick),
            cx,
        )
    });
    let focus_view = view.clone();
    let render_view = view.clone();
    let (dialog_id, close_fn) = open_owned_dialog(
        ctx.registry,
        OwnedDialogSpec {
            title,
            width: 360.,
            initial_focus: Rc::new(move |window, cx| {
                focus_view.read(cx).initial_focus_handle().focus(window, cx);
            }),
            body: Rc::new(move |_, _| div().w_full().child(render_view.clone()).into_any_element()),
            on_dismiss: None,
        },
        window,
        cx,
    );
    *close_slot.borrow_mut() = Some(close_fn);
    dialog_id
}

pub struct TerminalStatePickerView {
    key_label: String,
    current_state: String,
    options: Vec<String>,
    option_handles: Vec<FocusHandle>,
    cancel_handle: FocusHandle,
    palette: CadetPalette,
    close: CloseSlot,
    on_pick: PickerCallback<String>,
    focus_handle: FocusHandle,
}

impl TerminalStatePickerView {
    fn new(
        key_label: String,
        current_state: String,
        options: Vec<String>,
        palette: CadetPalette,
        close: CloseSlot,
        on_pick: PickerCallback<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let option_handles = (0..options.len())
            .map(|_| cx.focus_handle().tab_stop(true))
            .collect();
        Self {
            key_label,
            current_state,
            options,
            option_handles,
            cancel_handle: cx.focus_handle().tab_stop(true),
            palette,
            close,
            on_pick,
            focus_handle: cx.focus_handle(),
        }
    }

    fn initial_focus_handle(&self) -> FocusHandle {
        self.option_handles
            .first()
            .cloned()
            .unwrap_or_else(|| self.focus_handle.clone())
    }

    fn focused_option(&self, window: &Window) -> Option<usize> {
        self.option_handles
            .iter()
            .position(|handle| handle.is_focused(window))
    }

    fn focus_option(&self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(handle) = self.option_handles.get(idx) {
            handle.focus(window, cx);
            cx.notify();
        }
    }

    fn confirm(&self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.options.get(idx).cloned() else {
            return;
        };
        let Some(close) = self.close.borrow_mut().take() else {
            return;
        };
        close(window, cx);
        (self.on_pick)(target, window, cx);
    }

    fn cancel(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(close) = self.close.borrow_mut().take() {
            close(window, cx);
        }
    }
}

impl Focusable for TerminalStatePickerView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for TerminalStatePickerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let weak = cx.weak_entity();
        let weak_cancel = cx.weak_entity();
        let focused_idx = self.focused_option(window);
        v_flex()
            .id("terminal-state-picker")
            .debug_selector(|| "terminal-state-picker".into())
            .role(Role::Group)
            .aria_label(format!("Complete {}", self.key_label))
            .track_focus(&self.focus_handle)
            .w_full()
            .p(px(12.))
            .gap(px(6.))
            .on_key_down(move |event, window, cx| {
                let key = event.keystroke.key.as_str();
                if event.keystroke.modifiers.modified() {
                    return;
                }
                let _ = weak.update(cx, |this, cx| match key {
                    "j" | "down" => {
                        if !this.options.is_empty() {
                            let next = match this.focused_option(window) {
                                Some(idx) => (idx + 1).min(this.options.len() - 1),
                                None => 0,
                            };
                            this.focus_option(next, window, cx);
                        }
                        cx.stop_propagation();
                    }
                    "k" | "up" => {
                        if !this.options.is_empty() {
                            let prev = match this.focused_option(window) {
                                Some(idx) => idx.saturating_sub(1),
                                None => this.options.len() - 1,
                            };
                            this.focus_option(prev, window, cx);
                        }
                        cx.stop_propagation();
                    }
                    "escape" => {
                        this.cancel(window, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                });
            })
            .child(
                accessible_label_node(
                    "terminal-picker-prompt",
                    format!("Choose a terminal state for {}.", self.key_label),
                )
                .debug_selector({
                    let key_label = self.key_label.clone();
                    move || format!("terminal-picker-prompt-{key_label}")
                })
                .text_size(px(12.))
                .text_color(palette.text_secondary)
                .pb(px(2.)),
            )
            .children(self.options.iter().enumerate().map(|(idx, state)| {
                let is_focused = focused_idx == Some(idx);
                let is_current = state == &self.current_state;
                let handle = self.option_handles[idx].clone();
                let weak_click = cx.weak_entity();
                let weak_key = cx.weak_entity();
                let aria = format!("Complete {} as {state}", self.key_label);
                h_flex()
                    .id(format!("terminal-opt-{state}"))
                    .debug_selector({
                        let state = state.clone();
                        move || format!("terminal-opt-{state}")
                    })
                    .role(Role::Button)
                    .aria_label(aria)
                    .key_context(CADET_CONTROL_CONTEXT)
                    .track_focus(&handle)
                    .focus_visible(move |s| s.shadow(focus_ring(palette.accent)))
                    .on_any_mouse_down(|_, window, _| window.prevent_default())
                    .h(px(32.))
                    .w_full()
                    .px(px(10.))
                    .gap(px(8.))
                    .items_center()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if is_focused {
                        palette.accent
                    } else {
                        palette.border_subtle
                    })
                    .cursor_pointer()
                    .bg(if is_focused {
                        palette.surface_selected
                    } else {
                        palette.surface_elevated
                    })
                    .hover(|s| s.bg(palette.surface_hover))
                    .on_key_down(move |event, window, cx| {
                        if !event.keystroke.modifiers.modified()
                            && matches!(event.keystroke.key.as_str(), "enter" | "space")
                        {
                            let _ = weak_key.update(cx, |this, cx| {
                                this.confirm(idx, window, cx);
                            });
                            window.prevent_default();
                            cx.stop_propagation();
                        }
                    })
                    .on_click(move |_, window, cx| {
                        let _ = weak_click.update(cx, |this, cx| {
                            this.confirm(idx, window, cx);
                        });
                    })
                    .child(status_glyph(StatusCategory::Terminal, &palette, 14.))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(13.))
                            .font_weight(if is_focused {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(palette.text_primary)
                            .child(state.clone()),
                    )
                    .when(is_current, |el| {
                        el.child(
                            div()
                                .text_size(px(11.))
                                .text_color(palette.text_muted)
                                .child("Current"),
                        )
                    })
            }))
            .child(h_flex().pt(px(6.)).justify_end().child({
                let weak_cancel_key = weak_cancel.clone();
                let cancel_focused = self.cancel_handle.is_focused(window);
                h_flex()
                    .id("terminal-picker-cancel")
                    .debug_selector(|| "terminal-picker-cancel".into())
                    .role(Role::Button)
                    .aria_label("Cancel completion")
                    .key_context(CADET_CONTROL_CONTEXT)
                    .track_focus(&self.cancel_handle)
                    .focus_visible(move |s| s.shadow(focus_ring(palette.accent)))
                    .on_any_mouse_down(|_, window, _| window.prevent_default())
                    .rounded(px(4.))
                    .border_1()
                    .border_color(if cancel_focused {
                        palette.accent
                    } else {
                        palette.border
                    })
                    .bg(palette.surface_elevated)
                    .px(px(10.))
                    .h(px(26.))
                    .items_center()
                    .text_size(px(12.))
                    .text_color(palette.text_secondary)
                    .cursor_pointer()
                    .hover(|s| s.bg(palette.surface_hover))
                    .on_key_down(move |event, window, cx| {
                        if !event.keystroke.modifiers.modified()
                            && matches!(event.keystroke.key.as_str(), "enter" | "space" | "escape")
                        {
                            let _ = weak_cancel_key.update(cx, |this, cx| {
                                this.cancel(window, cx);
                            });
                            window.prevent_default();
                            cx.stop_propagation();
                        }
                    })
                    .on_click(move |_, window, cx| {
                        let _ = weak_cancel.update(cx, |this, cx| {
                            this.cancel(window, cx);
                        });
                    })
                    .child("Cancel")
            }))
    }
}

pub fn open_priority_picker(
    ctx: TriageContext,
    row: TaskRow,
    priorities: cadet_core::Priorities,
    on_pick: impl Fn(Priority, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    let close_slot: CloseSlot = Rc::new(RefCell::new(None));
    let view = cx.new(|cx| {
        PriorityPickerView::new(
            row.summary.priority,
            priorities,
            ctx.palette,
            Rc::clone(&close_slot),
            Rc::new(on_pick),
            cx,
        )
    });
    let focus_view = view.clone();
    let render_view = view.clone();
    let title = if row.summary.key.number == 0 {
        "Set Priority".into()
    } else {
        format!("Set Priority · {}", row.summary.key)
    };
    let (dialog_id, close_fn) = open_owned_dialog(
        ctx.registry,
        OwnedDialogSpec {
            title,
            width: 320.,
            initial_focus: Rc::new(move |window, cx| focus_view.focus_handle(cx).focus(window, cx)),
            body: Rc::new(move |_, _| div().w_full().child(render_view.clone()).into_any_element()),
            on_dismiss: None,
        },
        window,
        cx,
    );
    *close_slot.borrow_mut() = Some(close_fn);
    dialog_id
}

pub struct PriorityPickerView {
    current: Priority,
    priorities: cadet_core::Priorities,
    selected: usize,
    palette: CadetPalette,
    close: CloseSlot,
    on_pick: PickerCallback<Priority>,
    focus_handle: FocusHandle,
}

impl PriorityPickerView {
    fn new(
        current: Priority,
        priorities: cadet_core::Priorities,
        palette: CadetPalette,
        close: CloseSlot,
        on_pick: PickerCallback<Priority>,
        cx: &mut Context<Self>,
    ) -> Self {
        let selected = priorities
            .position_ignore_case(current.as_str())
            .unwrap_or_else(|| priorities.default_index());
        Self {
            current,
            priorities,
            selected,
            palette,
            close,
            on_pick,
            focus_handle: cx.focus_handle(),
        }
    }

    fn confirm(&self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(value) = self.priorities.values.get(idx) else {
            return;
        };
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
        (self.on_pick)(Priority::from(value.clone()), window, cx);
    }

    fn cancel(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
    }
}

impl Focusable for PriorityPickerView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for PriorityPickerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let weak = cx.weak_entity();
        let list_focused = self.focus_handle.is_focused(window);
        let len = self.priorities.values.len();
        v_flex()
            .id("triage-priority-picker")
            .role(Role::ListBox)
            .aria_label("Priorities")
            .aria_size_of_set(len)
            .track_focus(&self.focus_handle)
            .w_full()
            .p(px(12.))
            .gap(px(4.))
            .on_key_down(move |event, window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                let key = event.keystroke.key.as_str();
                let _ = weak.update(cx, |this, cx| match key {
                    "j" | "down" => {
                        this.selected =
                            (this.selected + 1).min(this.priorities.values.len().saturating_sub(1));
                        if !this.focus_handle.is_focused(window) {
                            this.focus_handle.focus(window, cx);
                        }
                        cx.notify();
                        cx.stop_propagation();
                    }
                    "k" | "up" => {
                        this.selected = this.selected.saturating_sub(1);
                        if !this.focus_handle.is_focused(window) {
                            this.focus_handle.focus(window, cx);
                        }
                        cx.notify();
                        cx.stop_propagation();
                    }
                    "enter" | "space" => {
                        if this.focus_handle.is_focused(window) && !window.default_prevented() {
                            this.confirm(this.selected, window, cx);
                            cx.stop_propagation();
                        }
                    }
                    "escape" => {
                        this.cancel(window, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                });
            })
            .children(
                self.priorities
                    .values
                    .iter()
                    .enumerate()
                    .map(|(idx, value)| {
                        let priority = Priority::from(value.clone());
                        let is_selected = idx == self.selected;
                        let is_current = priority == self.current;
                        let label = priority_label(&priority);
                        let option_label = if is_current {
                            format!("{label}, current")
                        } else {
                            label.to_string()
                        };
                        let weak_click = cx.weak_entity();
                        interactive_control(
                            h_flex().id(format!("priority-opt-{idx}-{label}")),
                            Role::ListBoxOption,
                            option_label,
                            true,
                            focus_ring(palette.accent),
                            move |_, window, cx| {
                                let _ = weak_click.update(cx, |this, cx| {
                                    this.confirm(idx, window, cx);
                                });
                            },
                        )
                        .aria_selected(is_selected)
                        .aria_position_in_set(idx)
                        .when(is_selected && list_focused, |el| {
                            el.aria_active_descendant()
                        })
                        .h(px(32.))
                        .w_full()
                        .px(px(10.))
                        .gap(px(8.))
                        .items_center()
                        .rounded(px(6.))
                        .bg(if is_selected {
                            palette.surface_selected
                        } else {
                            palette.surface_elevated
                        })
                        .hover(|s| s.bg(palette.surface_hover))
                        .child(priority_icon(&priority, &self.priorities, &palette, 14.))
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(13.))
                                .font_weight(if is_selected {
                                    FontWeight::MEDIUM
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(palette.text_primary)
                                .child(label),
                        )
                        .when(is_current, |el| {
                            el.child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(palette.text_muted)
                                    .child("Current"),
                            )
                        })
                    }),
            )
    }
}

pub fn open_due_picker(
    ctx: TriageContext,
    row: TaskRow,
    today: jiff::civil::Date,
    on_submit: impl Fn(Option<String>, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    let close_slot: CloseSlot = Rc::new(RefCell::new(None));
    let reg_for_focus = ctx.registry.clone();
    let view = cx.new(|cx| {
        DuePickerView::new(
            row.summary.due,
            today,
            ctx.palette,
            reg_for_focus,
            Rc::clone(&close_slot),
            Rc::new(on_submit),
            window,
            cx,
        )
    });
    let focus_input = view.read(cx).input.clone();
    let render_view = view.clone();
    let title = if row.summary.key.number == 0 {
        "Set Due Date".into()
    } else {
        format!("Set Due Date · {}", row.summary.key)
    };
    let (dialog_id, close_fn) = open_owned_dialog(
        ctx.registry,
        OwnedDialogSpec {
            title,
            width: 380.,
            initial_focus: Rc::new(move |window, cx| {
                focus_input.update(cx, |input, cx| input.focus(window, cx));
            }),
            body: Rc::new(move |_, _| div().w_full().child(render_view.clone()).into_any_element()),
            on_dismiss: None,
        },
        window,
        cx,
    );
    *close_slot.borrow_mut() = Some(close_fn);
    dialog_id
}

pub struct DuePickerView {
    input: Entity<InputState>,
    today: jiff::civil::Date,
    selected_preset: usize,
    preset_selected: bool,
    palette: CadetPalette,
    close: CloseSlot,
    on_submit: PickerCallback<Option<String>>,
    _subscriptions: Vec<Subscription>,
}

const DUE_PRESETS: [(&str, Option<&str>); 4] = [
    ("Today", Some("today")),
    ("Tomorrow", Some("tomorrow")),
    ("+7 days", Some("+7d")),
    ("Clear due date", None),
];

impl DuePickerView {
    #[allow(clippy::too_many_arguments)]
    fn new(
        current_due: Option<String>,
        today: jiff::civil::Date,
        palette: CadetPalette,
        registry: Entity<GpuiShortcutRegistry>,
        close: CloseSlot,
        on_submit: PickerCallback<Option<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            let mut state =
                InputState::new(window, cx).placeholder("today, tomorrow, +3d, 2026-08-20");
            if let Some(due) = current_due.as_deref() {
                state.set_value(due, window, cx);
            }
            state
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this, _state, event: &InputEvent, window, cx| match event {
                InputEvent::Focus => {
                    let window_id = window.window_handle().window_id();
                    registry.update(cx, |reg, _| reg.interrupt(window_id));
                }
                InputEvent::Change => {
                    this.preset_selected = false;
                    this.selected_preset = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.submit_input(window, cx);
                }
                InputEvent::Blur => {}
            },
        );
        Self {
            input,
            today,
            selected_preset: 0,
            preset_selected: false,
            palette,
            close,
            on_submit,
            _subscriptions: vec![sub],
        }
    }

    fn uses_preset(&self, cx: &App) -> bool {
        self.preset_selected || self.input.read(cx).value().trim().is_empty()
    }

    fn resolved_enter_value(
        &self,
        cx: &App,
    ) -> Result<(Option<String>, Option<&'static str>), String> {
        if self.uses_preset(cx) {
            let (label, spec) = DUE_PRESETS[self.selected_preset];
            match spec {
                Some(s) => resolve_due(s, self.today)
                    .map(|date| (Some(date), Some(label)))
                    .map_err(|e| e.to_string()),
                None => Ok((None, Some(label))),
            }
        } else {
            let raw = self.input.read(cx).value().to_string();
            resolve_due(raw.trim(), self.today)
                .map(|date| (Some(date), None))
                .map_err(|e| e.to_string())
        }
    }

    fn enter_summary(&self, cx: &App) -> (String, bool, bool) {
        match self.resolved_enter_value(cx) {
            Ok((Some(date), Some(label))) => (format!("Enter sets {date} ({label})"), false, true),
            Ok((Some(date), None)) => (format!("Enter sets {date}"), false, true),
            Ok((None, _)) => ("Enter clears due date".to_string(), false, true),
            Err(err) => (
                format!("{err} — Enter will not save (use ↑/↓ for a preset)"),
                true,
                false,
            ),
        }
    }

    fn submit_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok((value, _)) = self.resolved_enter_value(cx) else {
            return;
        };
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
        (self.on_submit)(value, window, cx);
    }

    fn apply_preset(&self, spec: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        let value = match spec {
            Some(s) => match resolve_due(s, self.today) {
                Ok(date) => Some(date),
                Err(_) => return,
            },
            None => None,
        };
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
        (self.on_submit)(value, window, cx);
    }

    fn cancel(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
    }
}

impl Render for DuePickerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let weak_down = cx.weak_entity();
        let weak_up = cx.weak_entity();
        let weak_keys = cx.weak_entity();
        let weak_save = cx.weak_entity();
        let weak_cancel = cx.weak_entity();
        let uses_preset = self.uses_preset(cx);
        let (hint_text, hint_is_error, can_save) = self.enter_summary(cx);

        v_flex()
            .id("triage-due-picker")
            .w_full()
            .p(px(12.))
            .gap(px(10.))
            .capture_action::<MoveDown>(move |_, _, cx| {
                let _ = weak_down.update(cx, |this, cx| {
                    this.selected_preset = (this.selected_preset + 1).min(DUE_PRESETS.len() - 1);
                    this.preset_selected = true;
                    cx.notify();
                });
                cx.stop_propagation();
            })
            .capture_action::<MoveUp>(move |_, _, cx| {
                let _ = weak_up.update(cx, |this, cx| {
                    this.selected_preset = this.selected_preset.saturating_sub(1);
                    this.preset_selected = true;
                    cx.notify();
                });
                cx.stop_propagation();
            })
            .on_key_down(move |event, window, cx| {
                let key = event.keystroke.key.as_str();
                if event.keystroke.modifiers.modified() {
                    return;
                }
                let _ = weak_keys.update(cx, |this, cx| match key {
                    "down" if !this.input.read(cx).focus_handle(cx).is_focused(window) => {
                        this.selected_preset =
                            (this.selected_preset + 1).min(DUE_PRESETS.len() - 1);
                        this.preset_selected = true;
                        this.input.update(cx, |input, cx| input.focus(window, cx));
                        cx.notify();
                        cx.stop_propagation();
                    }
                    "up" if !this.input.read(cx).focus_handle(cx).is_focused(window) => {
                        this.selected_preset = this.selected_preset.saturating_sub(1);
                        this.preset_selected = true;
                        this.input.update(cx, |input, cx| input.focus(window, cx));
                        cx.notify();
                        cx.stop_propagation();
                    }
                    "escape" => {
                        this.cancel(window, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                });
            })
            .child(
                Input::new(&self.input)
                    .aria_label("Due date")
                    .cleanable(true),
            )
            .child(if hint_is_error {
                live_alert("due-picker-enter-hint", hint_text)
                    .text_size(px(11.))
                    .text_color(palette.danger)
                    .into_any_element()
            } else {
                live_status("due-picker-enter-hint", hint_text)
                    .font_family(palette.mono_font)
                    .text_size(px(11.))
                    .text_color(palette.success)
                    .into_any_element()
            })
            .child(
                v_flex()
                    .id("due-presets-list")
                    .role(Role::Group)
                    .aria_label("Due date presets")
                    .gap(px(2.))
                    .children(DUE_PRESETS.iter().enumerate().map(|(idx, &(label, spec))| {
                        let is_selected = uses_preset && idx == self.selected_preset;
                        let hint = spec
                            .and_then(|s| resolve_due(s, self.today).ok())
                            .unwrap_or_default();
                        let button_label = if hint.is_empty() {
                            label.to_string()
                        } else {
                            format!("{label}, {hint}")
                        };
                        let weak_click = cx.weak_entity();
                        accessible_button(
                            h_flex().id(format!("due-preset-{idx}")),
                            button_label,
                            true,
                            &palette,
                            move |window, cx| {
                                let _ = weak_click.update(cx, |this, cx| {
                                    this.apply_preset(spec, window, cx);
                                });
                            },
                        )
                        .h(px(30.))
                        .w_full()
                        .px(px(10.))
                        .items_center()
                        .justify_between()
                        .rounded(px(5.))
                        .bg(if is_selected {
                            palette.surface_selected
                        } else {
                            palette.surface_elevated
                        })
                        .hover(|s| s.bg(palette.surface_hover))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(palette.text_primary)
                                .child(label),
                        )
                        .when(!hint.is_empty(), |el| {
                            el.child(
                                div()
                                    .font_family(palette.mono_font)
                                    .text_size(px(11.))
                                    .text_color(palette.text_muted)
                                    .child(hint),
                            )
                        })
                    })),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap(px(8.))
                    .pt(px(4.))
                    .child(
                        accessible_button(
                            div().id("due-cancel-btn"),
                            "Cancel",
                            true,
                            &palette,
                            move |window, cx| {
                                let _ = weak_cancel.update(cx, |this, cx| {
                                    this.cancel(window, cx);
                                });
                            },
                        )
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(palette.border)
                        .bg(palette.surface_elevated)
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .text_color(palette.text_secondary)
                        .hover(|s| s.bg(palette.surface_hover))
                        .child("Cancel"),
                    )
                    .child(
                        accessible_primary_button(
                            div().id("due-save-btn"),
                            "Apply",
                            can_save,
                            &palette,
                            move |window, cx| {
                                let _ = weak_save.update(cx, |this, cx| {
                                    this.submit_input(window, cx);
                                });
                            },
                        )
                        .h(px(28.))
                        .px(px(12.))
                        .rounded(px(5.))
                        .bg(if can_save {
                            palette.accent
                        } else {
                            palette.surface_selected
                        })
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if can_save {
                            palette.accent_foreground
                        } else {
                            palette.text_muted
                        })
                        .child("Apply"),
                    ),
            )
    }
}

pub fn open_tag_picker(
    ctx: TriageContext,
    row: TaskRow,
    existing_project_tags: Vec<String>,
    on_submit: impl Fn(TagChange, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    let close_slot: CloseSlot = Rc::new(RefCell::new(None));
    let reg_for_focus = ctx.registry.clone();
    let view = cx.new(|cx| {
        TagPickerView::new(
            row.summary.tags,
            existing_project_tags,
            ctx.palette,
            reg_for_focus,
            Rc::clone(&close_slot),
            Rc::new(on_submit),
            window,
            cx,
        )
    });
    let focus_input = view.read(cx).input.clone();
    let render_view = view.clone();
    let title = if row.summary.key.number == 0 {
        "Edit Tags".into()
    } else {
        format!("Edit Tags · {}", row.summary.key)
    };
    let (dialog_id, close_fn) = open_owned_dialog(
        ctx.registry,
        OwnedDialogSpec {
            title,
            width: 400.,
            initial_focus: Rc::new(move |window, cx| {
                focus_input.update(cx, |input, cx| input.focus(window, cx));
            }),
            body: Rc::new(move |_, _| div().w_full().child(render_view.clone()).into_any_element()),
            on_dismiss: None,
        },
        window,
        cx,
    );
    *close_slot.borrow_mut() = Some(close_fn);
    dialog_id
}

pub struct TagPickerView {
    input: Entity<InputState>,
    initial_tags: Vec<String>,
    selected_tags: BTreeSet<String>,
    all_tags: BTreeSet<String>,
    input_error: Option<String>,
    palette: CadetPalette,
    close: CloseSlot,
    on_submit: PickerCallback<TagChange>,
    _subscriptions: Vec<Subscription>,
}

impl TagPickerView {
    #[allow(clippy::too_many_arguments)]
    fn new(
        current_tags: Vec<String>,
        existing_project_tags: Vec<String>,
        palette: CadetPalette,
        registry: Entity<GpuiShortcutRegistry>,
        close: CloseSlot,
        on_submit: PickerCallback<TagChange>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Add a tag and press Enter"));
        let mut all_tags: BTreeSet<String> = existing_project_tags.into_iter().collect();
        let mut selected_tags = BTreeSet::new();
        for tag in &current_tags {
            all_tags.insert(tag.clone());
            selected_tags.insert(tag.clone());
        }
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Focus => {
                    let window_id = window.window_handle().window_id();
                    registry.update(cx, |reg, _| reg.interrupt(window_id));
                }
                InputEvent::Change => {
                    let raw = state.read(cx).value().to_string();
                    this.input_error = if raw.trim().is_empty() {
                        None
                    } else {
                        parse_tag(&raw).err()
                    };
                    cx.notify();
                }
                InputEvent::PressEnter { secondary, .. } => {
                    let raw = state.read(cx).value().to_string();
                    if *secondary || raw.trim().is_empty() {
                        this.save(window, cx);
                    } else {
                        this.add_input_tag(window, cx);
                    }
                }
                InputEvent::Blur => {}
            },
        );
        Self {
            input,
            initial_tags: current_tags,
            selected_tags,
            all_tags,
            input_error: None,
            palette,
            close,
            on_submit,
            _subscriptions: vec![sub],
        }
    }

    fn add_input_tag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let raw = self.input.read(cx).value().to_string();
        if raw.trim().is_empty() {
            return true;
        }
        match parse_tag(&raw) {
            Ok(tag) => {
                self.all_tags.insert(tag.clone());
                self.selected_tags.insert(tag);
                self.input_error = None;
                self.input
                    .update(cx, |state, cx| state.set_value("", window, cx));
                cx.notify();
                true
            }
            Err(err) => {
                self.input_error = Some(err);
                cx.notify();
                false
            }
        }
    }

    fn toggle_tag(&mut self, tag: &str, cx: &mut Context<Self>) {
        if !self.selected_tags.remove(tag) {
            self.selected_tags.insert(tag.to_string());
        }
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.add_input_tag(window, cx) {
            return;
        }
        let change = TagChange::between(&self.initial_tags, &self.selected_tags);
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
        (self.on_submit)(change, window, cx);
    }

    fn cancel(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
    }
}

impl Render for TagPickerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let weak_keys = cx.weak_entity();
        let weak_save = cx.weak_entity();
        let weak_cancel = cx.weak_entity();
        let tags: Vec<String> = self.all_tags.iter().cloned().collect();

        v_flex()
            .id("triage-tag-picker")
            .w_full()
            .p(px(12.))
            .gap(px(10.))
            .on_key_down(move |event, window, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    let _ = weak_keys.update(cx, |this, cx| {
                        this.cancel(window, cx);
                    });
                    cx.stop_propagation();
                }
            })
            .child(
                Input::new(&self.input)
                    .aria_label("Add tag")
                    .cleanable(true),
            )
            .when_some(self.input_error.clone(), |el, err| {
                el.child(
                    live_alert("tag-picker-error", err)
                        .text_size(px(11.))
                        .text_color(palette.danger),
                )
            })
            .child(
                v_flex()
                    .id("tag-picker-scroll")
                    .role(Role::Group)
                    .aria_label("Tags")
                    .max_h(px(220.))
                    .overflow_y_scroll()
                    .gap(px(2.))
                    .when(tags.is_empty(), |el| {
                        el.child(
                            accessible_label_node(
                                "tag-picker-empty",
                                "No tags yet. Type a name and press Enter.",
                            )
                            .py(px(8.))
                            .text_size(px(12.))
                            .text_color(palette.text_muted),
                        )
                    })
                    .children(tags.into_iter().enumerate().map(|(idx, tag)| {
                        let checked = self.selected_tags.contains(&tag);
                        let tag_click = tag.clone();
                        let weak_toggle = cx.weak_entity();
                        accessible_checkbox(
                            h_flex().id(format!("tag-opt-{idx}-{tag}")),
                            tag.clone(),
                            checked,
                            true,
                            &palette,
                            move |_, cx| {
                                let _ = weak_toggle.update(cx, |this, cx| {
                                    this.toggle_tag(&tag_click, cx);
                                });
                            },
                        )
                        .h(px(28.))
                        .w_full()
                        .px(px(8.))
                        .gap(px(8.))
                        .items_center()
                        .rounded(px(5.))
                        .bg(if checked {
                            palette.accent_muted
                        } else {
                            palette.surface_elevated
                        })
                        .hover(|s| s.bg(palette.surface_hover))
                        .child(
                            div()
                                .size(px(14.))
                                .rounded(px(3.))
                                .border_1()
                                .border_color(if checked {
                                    palette.accent
                                } else {
                                    palette.border_strong
                                })
                                .bg(if checked {
                                    palette.accent
                                } else {
                                    palette.canvas
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(checked, |el| {
                                    el.child(
                                        Icon::new(IconName::Check)
                                            .size(px(10.))
                                            .text_color(palette.accent_foreground),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(palette.text_primary)
                                .child(tag),
                        )
                    })),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap(px(8.))
                    .pt(px(4.))
                    .child(
                        accessible_button(
                            div().id("tag-cancel-btn"),
                            "Cancel",
                            true,
                            &palette,
                            move |window, cx| {
                                let _ = weak_cancel.update(cx, |this, cx| {
                                    this.cancel(window, cx);
                                });
                            },
                        )
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(palette.border)
                        .bg(palette.surface_elevated)
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .text_color(palette.text_secondary)
                        .hover(|s| s.bg(palette.surface_hover))
                        .child("Cancel"),
                    )
                    .child(
                        accessible_primary_button(
                            div().id("tag-save-btn"),
                            "Save Tags",
                            true,
                            &palette,
                            move |window, cx| {
                                let _ = weak_save.update(cx, |this, cx| {
                                    this.save(window, cx);
                                });
                            },
                        )
                        .h(px(28.))
                        .px(px(12.))
                        .rounded(px(5.))
                        .bg(palette.accent)
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.accent_foreground)
                        .hover(|s| s.bg(palette.accent_hover))
                        .child("Save Tags"),
                    ),
            )
    }
}

pub fn open_delete_confirm(
    ctx: TriageContext,
    row: TaskRow,
    on_confirm: impl Fn(WeakEntity<DeleteConfirmView>, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    let close_slot: CloseSlot = Rc::new(RefCell::new(None));
    let closed_flag = Rc::new(Cell::new(false));
    let view = cx.new(|cx| {
        DeleteConfirmView::new(
            crate::task_changes::task_number_label(&row.summary.key),
            row.summary.title,
            row.backend,
            ctx.palette,
            Rc::clone(&close_slot),
            Rc::clone(&closed_flag),
            Rc::new(on_confirm),
            cx,
        )
    });
    let focus_view = view.clone();
    let render_view = view.clone();
    let title = if row.summary.key.number == 0 {
        "Delete task?".into()
    } else {
        format!("Delete {}?", row.summary.key)
    };
    let (dialog_id, close_fn) = open_owned_dialog(
        ctx.registry,
        OwnedDialogSpec {
            title,
            width: 400.,
            initial_focus: Rc::new(move |window, cx| focus_view.focus_handle(cx).focus(window, cx)),
            body: Rc::new(move |_, _| div().w_full().child(render_view.clone()).into_any_element()),
            on_dismiss: Some(Rc::new(move |_| closed_flag.set(true))),
        },
        window,
        cx,
    );
    *close_slot.borrow_mut() = Some(close_fn);
    dialog_id
}

pub struct DeleteConfirmView {
    key_label: String,
    title: String,
    backend: BackendKind,
    palette: CadetPalette,
    close: CloseSlot,
    closed: Rc<Cell<bool>>,
    submitting: bool,
    error: Option<String>,
    on_confirm: DeleteConfirmFn,
    focus_handle: FocusHandle,
}

impl DeleteConfirmView {
    #[allow(clippy::too_many_arguments)]
    fn new(
        key_label: String,
        title: String,
        backend: BackendKind,
        palette: CadetPalette,
        close: CloseSlot,
        closed: Rc<Cell<bool>>,
        on_confirm: DeleteConfirmFn,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            key_label,
            title,
            backend,
            palette,
            close,
            closed,
            submitting: false,
            error: None,
            on_confirm,
            focus_handle: cx.focus_handle(),
        }
    }

    pub fn close_dialog(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.closed.set(true);
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
    }

    pub fn set_error(&mut self, error: String, cx: &mut Context<Self>) {
        self.submitting = false;
        self.error = Some(error);
        cx.notify();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.get()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.submitting {
            return;
        }
        self.submitting = true;
        self.error = None;
        self.focus_handle.focus(window, cx);
        cx.notify();
        (self.on_confirm)(cx.weak_entity(), window, cx);
    }

    fn cancel(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_dialog(window, cx);
    }
}

impl Focusable for DeleteConfirmView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for DeleteConfirmView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let weak_keys = cx.weak_entity();
        let weak_cancel = cx.weak_entity();
        let weak_confirm = cx.weak_entity();
        let note = match self.backend {
            BackendKind::Markdown => {
                "The task file will be deleted. Undo can usually revert Markdown changes, though it may be unavailable."
            }
            BackendKind::LocalDb => {
                "This task will be permanently deleted from the local database."
            }
            BackendKind::Remote => "This task will be permanently deleted from the remote server.",
        };

        let key_aria = if self.key_label == "◇" {
            "this task"
        } else {
            self.key_label.as_str()
        };
        let key_value_aria = if self.key_label == "◇" {
            "Waiting for a task number".to_string()
        } else {
            self.key_label.clone()
        };
        v_flex()
            .id("triage-delete-confirm")
            .role(Role::Group)
            .aria_label(format!("Delete {key_aria}?"))
            .track_focus(&self.focus_handle)
            .w_full()
            .p(px(16.))
            .gap(px(12.))
            .on_key_down(move |event, window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                let key = event.keystroke.key.as_str();
                let _ = weak_keys.update(cx, |this, cx| match key {
                    "enter" => {
                        if this.focus_handle.is_focused(window) && !window.default_prevented() {
                            this.confirm(window, cx);
                            cx.stop_propagation();
                        }
                    }
                    "escape" => {
                        this.cancel(window, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                });
            })
            .child(
                v_flex()
                    .gap(px(4.))
                    .child(
                        div()
                            .id("delete-task-key")
                            .role(Role::Label)
                            .aria_value(key_value_aria)
                            .font_family(palette.mono_font)
                            .text_size(px(12.))
                            .text_color(palette.text_muted)
                            .child(self.key_label.clone()),
                    )
                    .child(
                        accessible_heading("delete-task-title", 2, self.title.clone())
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_primary),
                    )
                    .child(
                        accessible_label_node("delete-task-note", note)
                            .pt(px(4.))
                            .text_size(px(12.))
                            .text_color(palette.text_secondary),
                    ),
            )
            .when_some(self.error.clone(), |el, err| {
                el.child(
                    h_flex()
                        .debug_selector({
                            let message = err.clone();
                            move || format!("delete-error-{message}")
                        })
                        .w_full()
                        .p(px(8.))
                        .gap(px(6.))
                        .items_start()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(palette.danger.alpha(0.45))
                        .bg(palette
                            .danger
                            .alpha(if palette.is_dark { 0.12 } else { 0.08 }))
                        .child(svg_icon("icons/triangle-alert.svg", 13., palette.danger))
                        .child(
                            live_alert("delete-error-message", err)
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.))
                                .text_color(palette.danger),
                        ),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        accessible_button(
                            div().id("delete-cancel-btn"),
                            "Cancel",
                            true,
                            &palette,
                            move |window, cx| {
                                let _ = weak_cancel.update(cx, |this, cx| {
                                    this.cancel(window, cx);
                                });
                            },
                        )
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(palette.border)
                        .bg(palette.surface_elevated)
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .text_color(palette.text_secondary)
                        .hover(|s| s.bg(palette.surface_hover))
                        .child("Cancel"),
                    )
                    .child(
                        interactive_control(
                            div()
                                .id("delete-confirm-btn")
                                .debug_selector(|| "delete-confirm-btn".to_string()),
                            Role::Button,
                            if self.submitting {
                                "Deleting…".to_string()
                            } else {
                                format!("Delete {key_aria}")
                            },
                            !self.submitting,
                            focus_ring(if palette.is_dark {
                                palette.canvas
                            } else {
                                palette.accent_foreground
                            }),
                            move |_, window, cx| {
                                let _ = weak_confirm.update(cx, |this, cx| {
                                    this.confirm(window, cx);
                                });
                            },
                        )
                        .h(px(28.))
                        .px(px(12.))
                        .rounded(px(5.))
                        .bg(if self.submitting {
                            palette.danger.alpha(0.65)
                        } else {
                            palette.danger
                        })
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if palette.is_dark {
                            palette.canvas
                        } else {
                            palette.accent_foreground
                        })
                        .child(if self.submitting {
                            "Deleting…"
                        } else {
                            "Delete Task"
                        }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shortcuts::build_shortcut_registry;
    use gpui::{TestAppContext, VisualTestContext};
    use gpui_component::Root;

    #[gpui::test]
    fn due_picker_hint_and_preset_highlight_match_enter_action(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let today = jiff::civil::date(2026, 8, 10);
        let mut slot = None;
        let window = cx.add_window(|window, cx| {
            let runtime = build_shortcut_registry(dir.path(), false, cx);
            let view = cx.new(|cx| {
                DuePickerView::new(
                    Some("2027-03-01".to_string()),
                    today,
                    CadetPalette::light(),
                    runtime.registry,
                    Rc::new(RefCell::new(None)),
                    Rc::new(|_, _, _| {}),
                    window,
                    cx,
                )
            });
            slot = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = slot.unwrap();
        let mut vcx = VisualTestContext::from_window(window.into(), cx);

        let (uses_preset, summary) =
            view.read_with(&vcx, |v, cx| (v.uses_preset(cx), v.enter_summary(cx)));
        assert!(!uses_preset);
        assert_eq!(summary, ("Enter sets 2027-03-01".to_string(), false, true));

        vcx.update(|window, cx| {
            let input = view.read(cx).input.clone();
            input.update(cx, |input, cx| input.focus(window, cx));
        });
        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        let (uses_preset, summary) =
            view.read_with(&vcx, |v, cx| (v.uses_preset(cx), v.enter_summary(cx)));
        assert!(uses_preset);
        assert_eq!(
            summary,
            ("Enter sets 2026-08-11 (Tomorrow)".to_string(), false, true)
        );

        vcx.simulate_keystrokes("cmd-a");
        vcx.simulate_input("not-a-date");
        vcx.run_until_parked();
        let (uses_preset, (text, is_error, can_save)) =
            view.read_with(&vcx, |v, cx| (v.uses_preset(cx), v.enter_summary(cx)));
        assert!(!uses_preset);
        assert!(is_error);
        assert!(!can_save);
        assert!(
            text.contains("Enter will not save"),
            "unexpected error hint: {text}"
        );

        vcx.simulate_keystrokes("cmd-a backspace");
        vcx.run_until_parked();
        let (uses_preset, summary) =
            view.read_with(&vcx, |v, cx| (v.uses_preset(cx), v.enter_summary(cx)));
        assert!(uses_preset);
        assert_eq!(
            summary,
            ("Enter sets 2026-08-10 (Today)".to_string(), false, true)
        );

        vcx.simulate_keystrokes("down down down");
        vcx.run_until_parked();
        let (uses_preset, summary) =
            view.read_with(&vcx, |v, cx| (v.uses_preset(cx), v.enter_summary(cx)));
        assert!(uses_preset);
        assert_eq!(summary, ("Enter clears due date".to_string(), false, true));
    }

    #[test]
    fn terminal_picker_labels_avoids_fictitious_zero_key_and_keeps_real_keys() {
        assert_eq!(
            terminal_picker_labels(&cadet_core::TaskKey::new("WRK", 0)),
            ("Complete task".to_string(), "this task".to_string())
        );
        assert_eq!(
            terminal_picker_labels(&cadet_core::TaskKey::new("TRAIL", 2)),
            ("Complete · TRAIL-2".to_string(), "TRAIL-2".to_string())
        );
    }
}
