use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use cadet_app::{check_title, parse_message, parse_tag, render_field_value};
use cadet_core::{
    FieldDef, FieldType, FieldValue, Priority, ProjectConfig, resolve_due, select_due_for_new_task,
};
use cadet_registry::BackendKind;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Role,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, accesskit::Toggled, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::dialog::{Cancel as DialogCancel, DialogId};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::switch::Switch;
use gpui_component::{Icon, IconName, h_flex, v_flex};
use gpui_shortcutkit::GpuiShortcutRegistry;

use crate::service::CreateDraft;
use crate::theme::CadetPalette;
use crate::views::a11y::{
    accessible_button, accessible_button_with_focus, accessible_checkbox,
    accessible_disclosure_with_focus, accessible_heading, accessible_label_node,
    accessible_primary_button, control_scope, focus_ring, init_tab_textarea_keybindings,
    interactive_control, live_alert, live_status, wrap_tab_traversable_textarea,
};
use crate::views::detail::{field_placeholder, parse_field_input};
use crate::views::glyphs::{
    format_due_label, kbd_hint, priority_icon, priority_label, project_monogram,
    state_status_category, status_glyph, svg_icon,
};
use crate::views::leave::{Leave, LeaveAnswer, LeaveDialog, LeaveStep, open_leave_dialog};
use crate::views::triage::{CloseDialogFn, CloseSlot, OwnedDialogSpec, open_guarded_dialog};

#[derive(Debug, Clone)]
pub struct CreateProjectOption {
    pub id: String,
    pub name: String,
    pub prefix: String,
    pub backend: BackendKind,
    pub config: Option<ProjectConfig>,
    pub error: Option<String>,
    pub existing_tags: Vec<String>,
}

pub struct CreateContext {
    pub registry: Entity<GpuiShortcutRegistry>,
    pub palette: CadetPalette,
    pub projects: Vec<CreateProjectOption>,
    pub default_project_id: String,
    pub global_due_default: Option<String>,
    pub today: jiff::civil::Date,
}

pub type CreateSubmitFn = Rc<dyn Fn(String, CreateDraft, bool, &mut Window, &mut App)>;

#[derive(Debug, Clone)]
enum SentRequiredFieldValue {
    Text(String),
    Bool(Option<bool>),
    Enum(Option<String>),
}

#[derive(Debug, Clone)]
struct SentCreateSnapshot {
    parent: Option<DraftParent>,
    project_id: String,
    title: String,
    body: String,
    literal: bool,
    state: String,
    priority: Priority,
    due_raw: String,
    no_due: bool,
    selected_tags: BTreeSet<String>,
    tag_input: String,
    required_fields: BTreeMap<String, SentRequiredFieldValue>,
}

#[derive(Debug, Clone)]
struct FailedCreateDraft {
    snapshot: SentCreateSnapshot,
    error: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CreatePopover {
    Project,
    State,
    Priority,
    Due,
    Tags,
}

pub enum RequiredFieldEditor {
    Input {
        def: FieldDef,
        input: Entity<InputState>,
        error: Option<String>,
    },
    Text {
        def: FieldDef,
        textarea: Entity<TextareaState>,
        error: Option<String>,
    },
    Bool {
        def: FieldDef,
        value: Option<bool>,
        error: Option<String>,
    },
    Enum {
        def: FieldDef,
        options: Vec<String>,
        value: Option<String>,
        expanded: bool,
        error: Option<String>,
        focus_handle: FocusHandle,
    },
    List {
        def: FieldDef,
        input: Entity<InputState>,
        error: Option<String>,
    },
}

impl RequiredFieldEditor {
    pub fn def(&self) -> &FieldDef {
        match self {
            Self::Input { def, .. }
            | Self::Text { def, .. }
            | Self::Bool { def, .. }
            | Self::Enum { def, .. }
            | Self::List { def, .. } => def,
        }
    }

    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Input { error, .. }
            | Self::Text { error, .. }
            | Self::Bool { error, .. }
            | Self::Enum { error, .. }
            | Self::List { error, .. } => error.as_deref(),
        }
    }

    fn set_error(&mut self, next: Option<String>) {
        match self {
            Self::Input { error, .. }
            | Self::Text { error, .. }
            | Self::Bool { error, .. }
            | Self::Enum { error, .. }
            | Self::List { error, .. } => *error = next,
        }
    }

    fn default_text(&self) -> Option<String> {
        let text = self.def().default.as_ref().map(render_field_value)?;
        Some(match self {
            // One-line inputs drop tabs.
            Self::Input { .. } | Self::List { .. } => text.replace('\t', ""),
            _ => text,
        })
    }

    fn parse_value(&self, cx: &App) -> Result<FieldValue, String> {
        if let Some(default) = &self.def().default
            && !self.differs_from_default(cx)
        {
            return Ok(default.clone());
        }
        match self {
            Self::Input { def, input, .. } => {
                let raw = input.read(cx).value().to_string();
                parse_field_input(def, &raw)?.ok_or_else(|| "Required field.".to_string())
            }
            Self::Text { def, textarea, .. } => {
                let raw = textarea.read(cx).value().to_string();
                parse_field_input(def, &raw)?.ok_or_else(|| "Required field.".to_string())
            }
            Self::Bool { value, .. } => match value {
                Some(b) => Ok(FieldValue::Bool(*b)),
                None => Err("Required field.".to_string()),
            },
            Self::Enum { value, .. } => match value {
                Some(s) => Ok(FieldValue::Str(s.clone())),
                None => Err("Required field.".to_string()),
            },
            Self::List { def, input, .. } => {
                let raw = input.read(cx).value().to_string();
                parse_field_input(def, &raw)?.ok_or_else(|| "Required field.".to_string())
            }
        }
    }

    fn entered(&self, cx: &App) -> Option<String> {
        match self {
            Self::Input { input, .. } | Self::List { input, .. } => {
                Some(input.read(cx).value().to_string())
            }
            Self::Text { textarea, .. } => Some(textarea.read(cx).value().to_string()),
            Self::Bool { value, .. } => value.map(|b| b.to_string()),
            Self::Enum { value, .. } => value.clone(),
        }
        .filter(|raw| !raw.trim().is_empty())
    }

    fn differs_from_default(&self, cx: &App) -> bool {
        self.entered(cx) != self.default_text()
    }

    fn has_text(&self, cx: &App) -> bool {
        self.entered(cx).is_some() && self.differs_from_default(cx)
    }

    fn snapshot(&self, cx: &App) -> (String, SentRequiredFieldValue) {
        let name = self.def().name.clone();
        let val = match self {
            Self::Input { input, .. } | Self::List { input, .. } => {
                SentRequiredFieldValue::Text(input.read(cx).value().to_string())
            }
            Self::Text { textarea, .. } => {
                SentRequiredFieldValue::Text(textarea.read(cx).value().to_string())
            }
            Self::Bool { value, .. } => SentRequiredFieldValue::Bool(*value),
            Self::Enum { value, .. } => SentRequiredFieldValue::Enum(value.clone()),
        };
        (name, val)
    }

    fn restore(&mut self, saved: &SentRequiredFieldValue, window: &mut Window, cx: &mut App) {
        match (self, saved) {
            (
                Self::Input { input, error, .. } | Self::List { input, error, .. },
                SentRequiredFieldValue::Text(raw),
            ) => {
                input.update(cx, |s, cx| s.set_value(raw.clone(), window, cx));
                *error = None;
            }
            (
                Self::Text {
                    textarea, error, ..
                },
                SentRequiredFieldValue::Text(raw),
            ) => {
                textarea.update(cx, |s, cx| s.set_value(raw.clone(), window, cx));
                *error = None;
            }
            (Self::Bool { value, error, .. }, SentRequiredFieldValue::Bool(v)) => {
                *value = *v;
                *error = None;
            }
            (
                Self::Enum {
                    value,
                    expanded,
                    error,
                    ..
                },
                SentRequiredFieldValue::Enum(v),
            ) => {
                *value = v.clone();
                *expanded = false;
                *error = None;
            }
            _ => {}
        }
    }

    fn reset(&mut self, window: &mut Window, cx: &mut App) {
        let default = self.def().default.clone();
        let text = self.default_text().unwrap_or_default();
        match self {
            Self::Input { input, error, .. } => {
                input.update(cx, |s, cx| s.set_value(text, window, cx));
                *error = None;
            }
            Self::Text {
                textarea, error, ..
            } => {
                textarea.update(cx, |s, cx| s.set_value(text, window, cx));
                *error = None;
            }
            Self::Bool { value, error, .. } => {
                *value = match default {
                    Some(FieldValue::Bool(b)) => Some(b),
                    _ => None,
                };
                *error = None;
            }
            Self::Enum {
                value,
                expanded,
                error,
                ..
            } => {
                *value = default.is_some().then_some(text);
                *expanded = false;
                *error = None;
            }
            Self::List { input, error, .. } => {
                input.update(cx, |s, cx| s.set_value(text, window, cx));
                *error = None;
            }
        }
    }
}

pub fn open_quick_create_modal(
    ctx: CreateContext,
    on_submit: impl Fn(String, CreateDraft, bool, &mut Window, &mut App) + 'static,
    on_dismiss: impl Fn(&mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> (DialogId, Entity<QuickCreateView>) {
    let close_slot: CloseSlot = Rc::new(RefCell::new(None));
    let view = cx.new(|cx| {
        QuickCreateView::new(ctx, Rc::clone(&close_slot), Rc::new(on_submit), window, cx)
    });
    let focus_title = view.read(cx).title_input.clone();
    let render_view = view.clone();
    let palette = view.read(cx).palette;

    let guarded = view.downgrade();
    let (dialog_id, close_fn) = open_guarded_dialog(
        view.read(cx).registry.clone(),
        OwnedDialogSpec {
            title: "New Task".to_string(),
            width: 580.,
            initial_focus: Rc::new(move |window, cx| {
                focus_title.update(cx, |input, cx| input.focus(window, cx));
            }),
            body: Rc::new(move |_, _| {
                div()
                    .w_full()
                    .bg(palette.surface_elevated)
                    .child(render_view.clone())
                    .into_any_element()
            }),
            on_dismiss: Some(Rc::new(on_dismiss)),
        },
        Rc::new(move |window, cx| {
            let holds_text = |view: &Entity<QuickCreateView>| {
                let view = view.read(cx);
                view.is_submitting || view.has_text(cx)
            };
            let Some(view) = guarded.upgrade().filter(holds_text) else {
                return true;
            };
            window.defer(cx, move |window, cx| {
                view.update(cx, |view, cx| view.cancel(window, cx));
            });
            false
        }),
        window,
        cx,
    );
    *close_slot.borrow_mut() = Some(close_fn);
    (dialog_id, view)
}

#[derive(Debug, Clone)]
pub struct DraftParent {
    pub project_id: String,
    pub uid: cadet_core::TaskUid,
    pub key: cadet_core::TaskKey,
    pub title: String,
}

pub struct QuickCreateView {
    parent: Option<DraftParent>,
    projects: Vec<CreateProjectOption>,
    selected_project_idx: usize,
    retained_unavailable_project: Option<String>,
    global_due_default: Option<String>,
    today: jiff::civil::Date,
    palette: CadetPalette,
    registry: Entity<GpuiShortcutRegistry>,
    close: CloseSlot,
    on_submit: CreateSubmitFn,
    title_input: Entity<InputState>,
    body_textarea: Entity<TextareaState>,
    literal: bool,
    shorthand_preview: Result<(String, String, Vec<String>), String>,
    title_error: Option<String>,
    state: String,
    priority: Priority,
    due_input: Entity<InputState>,
    no_due: bool,
    due_preview: Result<Option<(String, bool)>, String>,
    selected_tags: BTreeSet<String>,
    tag_input: Entity<InputState>,
    tag_error: Option<String>,
    required_fields: Vec<RequiredFieldEditor>,
    active_popover: Option<CreatePopover>,
    project_pill_focus: FocusHandle,
    state_pill_focus: FocusHandle,
    priority_pill_focus: FocusHandle,
    due_pill_focus: FocusHandle,
    tags_pill_focus: FocusHandle,
    modal_focus: FocusHandle,
    cancel_btn_focus: FocusHandle,
    refocus_title: bool,
    create_more: bool,
    is_submitting: bool,
    pending_more_draft: Option<SentCreateSnapshot>,
    failed_more_drafts: Vec<FailedCreateDraft>,
    form_error: Option<String>,
    status_notice: Option<String>,
    question: Option<(Entity<LeaveDialog>, CloseDialogFn)>,
    _core_subscriptions: Vec<Subscription>,
    _field_subscriptions: Vec<Subscription>,
}

impl QuickCreateView {
    fn new(
        ctx: CreateContext,
        close: CloseSlot,
        on_submit: CreateSubmitFn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        init_tab_textarea_keybindings(cx);
        let selected_project_idx = ctx
            .projects
            .iter()
            .position(|p| p.id == ctx.default_project_id)
            .or_else(|| ctx.projects.iter().position(|p| p.config.is_some()))
            .unwrap_or(0);
        let initial_state = ctx.projects[selected_project_idx]
            .config
            .as_ref()
            .map(|c| c.workflow.initial.clone())
            .unwrap_or_else(|| "todo".to_string());

        let title_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Task title ([tag] Title | description)")
        });
        let body_textarea =
            cx.new(|cx| TextareaState::new(window, cx).placeholder("Add description…"));
        let due_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("today, tomorrow, +3d, 2026-08-20"));
        let tag_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Add tag and press Enter"));

        let mut core_subscriptions = Vec::new();

        core_subscriptions.push(cx.subscribe_in(
            &title_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Focus => {
                    let window_id = window.window_handle().window_id();
                    this.registry.update(cx, |reg, _| reg.interrupt(window_id));
                }
                InputEvent::Change => {
                    this.refresh_shorthand_preview(cx);
                    this.title_error = None;
                    this.form_error = None;
                    cx.notify();
                }
                InputEvent::PressEnter {
                    secondary: true, ..
                } => {
                    this.submit(window, cx);
                }
                InputEvent::PressEnter { .. } | InputEvent::Blur => {}
            },
        ));

        core_subscriptions.push(cx.subscribe_in(
            &body_textarea,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Focus => {
                    let window_id = window.window_handle().window_id();
                    this.registry.update(cx, |reg, _| reg.interrupt(window_id));
                }
                InputEvent::Change => {
                    this.form_error = None;
                    cx.notify();
                }
                InputEvent::PressEnter {
                    secondary: true, ..
                } => {
                    this.submit(window, cx);
                }
                InputEvent::PressEnter { .. } | InputEvent::Blur => {}
            },
        ));

        core_subscriptions.push(cx.subscribe_in(
            &due_input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Focus => {
                    let window_id = window.window_handle().window_id();
                    this.registry.update(cx, |reg, _| reg.interrupt(window_id));
                }
                InputEvent::Change => {
                    if !state.read(cx).value().trim().is_empty() {
                        this.no_due = false;
                    }
                    this.refresh_due_preview(cx);
                    this.form_error = None;
                    cx.notify();
                }
                InputEvent::PressEnter {
                    secondary: true, ..
                } => {
                    this.submit(window, cx);
                }
                InputEvent::PressEnter { .. } => {
                    this.close_popover(true, window, cx);
                }
                InputEvent::Blur => {}
            },
        ));

        core_subscriptions.push(cx.subscribe_in(
            &tag_input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Focus => {
                    let window_id = window.window_handle().window_id();
                    this.registry.update(cx, |reg, _| reg.interrupt(window_id));
                }
                InputEvent::Change => {
                    let raw = state.read(cx).value().to_string();
                    this.tag_error = if raw.trim().is_empty() {
                        None
                    } else {
                        parse_tag(&raw).err()
                    };
                    cx.notify();
                }
                InputEvent::PressEnter { secondary, .. } => {
                    if *secondary {
                        this.submit(window, cx);
                    } else {
                        this.add_input_tag(window, cx);
                    }
                }
                InputEvent::Blur => {}
            },
        ));

        let initial_priority = ctx
            .projects
            .get(selected_project_idx)
            .and_then(|p| p.config.as_ref())
            .map(|c| c.priorities.default_priority())
            .unwrap_or(Priority::Normal);

        let mut this = Self {
            projects: ctx.projects,
            selected_project_idx,
            retained_unavailable_project: None,
            global_due_default: ctx.global_due_default,
            today: ctx.today,
            palette: ctx.palette,
            registry: ctx.registry,
            close,
            on_submit,
            title_input,
            body_textarea,
            literal: false,
            shorthand_preview: Ok((String::new(), String::new(), Vec::new())),
            title_error: None,
            state: initial_state,
            priority: initial_priority,
            due_input,
            no_due: false,
            due_preview: Ok(None),
            selected_tags: BTreeSet::new(),
            tag_input,
            tag_error: None,
            required_fields: Vec::new(),
            active_popover: None,
            project_pill_focus: cx.focus_handle(),
            state_pill_focus: cx.focus_handle(),
            priority_pill_focus: cx.focus_handle(),
            due_pill_focus: cx.focus_handle(),
            tags_pill_focus: cx.focus_handle(),
            modal_focus: cx.focus_handle(),
            cancel_btn_focus: cx.focus_handle(),
            refocus_title: false,
            create_more: false,
            is_submitting: false,
            parent: None,
            pending_more_draft: None,
            failed_more_drafts: Vec::new(),
            form_error: None,
            status_notice: None,
            question: None,
            _core_subscriptions: core_subscriptions,
            _field_subscriptions: Vec::new(),
        };
        this.rebuild_required_fields(window, cx);
        this.refresh_due_preview(cx);
        this
    }

    pub fn set_parent(&mut self, parent: DraftParent, cx: &mut Context<Self>) {
        self.parent = Some(parent);
        cx.notify();
    }

    pub fn parent(&self) -> Option<&DraftParent> {
        self.parent.as_ref()
    }

    pub fn focus_title(&self, window: &mut Window, cx: &mut App) {
        self.title_input
            .update(cx, |input, cx| input.focus(window, cx));
    }

    pub fn title_input(&self) -> &Entity<InputState> {
        &self.title_input
    }

    pub fn body_textarea(&self) -> &Entity<TextareaState> {
        &self.body_textarea
    }

    pub fn due_input(&self) -> &Entity<InputState> {
        &self.due_input
    }

    pub fn tag_input(&self) -> &Entity<InputState> {
        &self.tag_input
    }

    pub fn has_form_text(&self, cx: &App) -> bool {
        let is_filled = |input: &Entity<InputState>| !input.read(cx).value().trim().is_empty();
        [&self.title_input, &self.due_input, &self.tag_input]
            .into_iter()
            .any(is_filled)
            || !self.body_textarea.read(cx).value().trim().is_empty()
            || !self.selected_tags.is_empty()
            || self.required_fields.iter().any(|field| field.has_text(cx))
    }

    pub fn is_submitting(&self) -> bool {
        self.is_submitting
    }

    // Whether closing the form would lose something the user typed.
    pub fn has_text(&self, cx: &App) -> bool {
        self.has_form_text(cx) || !self.failed_more_drafts.is_empty()
    }

    pub fn failed_draft_count(&self) -> usize {
        self.failed_more_drafts.len()
    }

    pub fn failed_draft_titles(&self) -> Vec<String> {
        self.failed_more_drafts
            .iter()
            .map(|d| d.snapshot.title.clone())
            .collect()
    }

    pub fn selected_tags(&self) -> &BTreeSet<String> {
        &self.selected_tags
    }

    pub fn set_state(&mut self, state: impl Into<String>, cx: &mut Context<Self>) {
        self.state = state.into();
        cx.notify();
    }

    pub fn set_priority(&mut self, priority: Priority, cx: &mut Context<Self>) {
        self.priority = priority;
        cx.notify();
    }

    pub fn sync_projects(&mut self, projects: Vec<CreateProjectOption>, cx: &mut Context<Self>) {
        let mut prev = self.selected_project().clone();
        self.projects = projects;
        if let Some(idx) = self.projects.iter().position(|p| p.id == prev.id) {
            self.selected_project_idx = idx;
            self.retained_unavailable_project = None;
            if let Some(cfg) = self.projects[idx].config.as_ref() {
                if !cfg.workflow.states.iter().any(|s| s == &self.state) {
                    self.state = cfg.workflow.initial.clone();
                }
                self.priority = cfg
                    .priorities
                    .resolve(self.priority.as_str())
                    .unwrap_or_else(|| cfg.priorities.default_priority());
            }
            self.refresh_due_preview(cx);
        } else {
            let prev_id = prev.id.clone();
            prev.config = None;
            prev.error = Some(format!("Project `{prev_id}` is no longer available."));
            self.projects.insert(0, prev);
            self.selected_project_idx = 0;
            self.retained_unavailable_project = Some(prev_id);
        }
        cx.notify();
    }

    fn can_restore_into_project(&self, project_id: &str) -> Result<usize, String> {
        let Some(idx) = self.projects.iter().position(|p| p.id == project_id) else {
            return Err(format!("Project `{project_id}` is no longer available."));
        };
        if self.projects[idx].config.is_none() {
            return Err(self.projects[idx]
                .error
                .clone()
                .unwrap_or_else(|| format!("Project `{project_id}` is not available.")));
        }
        Ok(idx)
    }

    pub fn restore_failed_draft(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if idx >= self.failed_more_drafts.len() {
            return;
        }
        let project_idx = match self
            .can_restore_into_project(&self.failed_more_drafts[idx].snapshot.project_id)
        {
            Ok(project_idx) => project_idx,
            Err(reason) => {
                self.form_error = Some(reason);
                self.status_notice = None;
                cx.notify();
                return;
            }
        };
        let target = if self.has_form_text(cx) {
            let current = FailedCreateDraft {
                snapshot: self.capture_snapshot(cx),
                error: "Set aside when you restored another draft".to_string(),
            };
            std::mem::replace(&mut self.failed_more_drafts[idx], current)
        } else {
            self.failed_more_drafts.remove(idx)
        };
        self.apply_snapshot(target.snapshot, project_idx, true, window, cx);
        self.form_error = None;
        self.status_notice = None;
        cx.notify();
    }

    pub fn dismiss_failed_draft(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx < self.failed_more_drafts.len() {
            self.failed_more_drafts.remove(idx);
            self.refocus_title = true;
            cx.notify();
        }
    }

    fn capture_snapshot(&self, cx: &App) -> SentCreateSnapshot {
        SentCreateSnapshot {
            parent: self.parent.clone(),
            project_id: self.selected_project().id.clone(),
            title: self.title_input.read(cx).value().to_string(),
            body: self.body_textarea.read(cx).value().to_string(),
            literal: self.literal,
            state: self.state.clone(),
            priority: self.priority.clone(),
            due_raw: self.due_input.read(cx).value().to_string(),
            no_due: self.no_due,
            selected_tags: self.selected_tags.clone(),
            tag_input: self.tag_input.read(cx).value().to_string(),
            required_fields: self
                .required_fields
                .iter()
                .map(|field| field.snapshot(cx))
                .collect(),
        }
    }

    fn clear_form_fields(&mut self, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.form_error = None;
        self.title_error = None;
        self.tag_error = None;
        self.active_popover = None;
        self.selected_tags.clear();
        self.no_due = false;
        self.title_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.body_textarea
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.due_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.tag_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        for field in &mut self.required_fields {
            field.reset(window, cx);
        }
        self.shorthand_preview = Ok((String::new(), String::new(), Vec::new()));
        self.refresh_due_preview(cx);
        if focus {
            self.focus_title(window, cx);
        }
    }

    fn apply_snapshot(
        &mut self,
        snapshot: SentCreateSnapshot,
        project_idx: usize,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_project_idx != project_idx {
            self.select_project(project_idx, window, cx);
        }
        self.parent = snapshot.parent;
        let valid_state = self
            .selected_project()
            .config
            .as_ref()
            .is_some_and(|c| c.workflow.states.iter().any(|s| s == &snapshot.state));
        if valid_state {
            self.state = snapshot.state;
        } else {
            self.state = self
                .selected_project()
                .config
                .as_ref()
                .map(|c| c.workflow.initial.clone())
                .unwrap_or_else(|| "todo".to_string());
        }
        self.priority = self
            .selected_project()
            .config
            .as_ref()
            .map(|c| {
                c.priorities
                    .resolve(snapshot.priority.as_str())
                    .unwrap_or_else(|| c.priorities.default_priority())
            })
            .unwrap_or(Priority::Normal);
        self.literal = snapshot.literal;
        self.no_due = snapshot.no_due;
        self.selected_tags = snapshot.selected_tags;
        self.active_popover = None;
        self.title_error = None;
        self.tag_error = None;
        self.title_input
            .update(cx, |s, cx| s.set_value(snapshot.title, window, cx));
        self.body_textarea
            .update(cx, |s, cx| s.set_value(snapshot.body, window, cx));
        self.due_input
            .update(cx, |s, cx| s.set_value(snapshot.due_raw, window, cx));
        self.tag_input
            .update(cx, |s, cx| s.set_value(snapshot.tag_input, window, cx));
        for field in &mut self.required_fields {
            let name = field.def().name.clone();
            if let Some(saved) = snapshot.required_fields.get(&name) {
                field.restore(saved, window, cx);
            } else {
                field.reset(window, cx);
            }
        }
        self.refresh_shorthand_preview(cx);
        self.refresh_due_preview(cx);
        if focus {
            self.focus_title(window, cx);
        }
    }

    // Why the last submit was not accepted, or `None` while it is on its way.
    pub fn refusal(&self) -> Option<&str> {
        (!self.is_submitting).then(|| {
            [&self.title_error, &self.form_error, &self.tag_error]
                .into_iter()
                .find_map(Option::as_deref)
                .unwrap_or("The new task is not complete yet.")
        })
    }

    pub fn selected_project_id(&self) -> &str {
        &self.selected_project().id
    }

    pub fn selected_state(&self) -> &str {
        &self.state
    }

    pub fn selected_priority(&self) -> Priority {
        self.priority.clone()
    }

    pub fn no_due(&self) -> bool {
        self.no_due
    }

    pub fn literal(&self) -> bool {
        self.literal
    }

    pub fn create_more(&self) -> bool {
        self.create_more
    }

    pub fn form_error(&self) -> Option<&str> {
        self.form_error.as_deref()
    }

    pub fn title_error(&self) -> Option<&str> {
        self.title_error.as_deref()
    }

    pub fn status_notice(&self) -> Option<&str> {
        self.status_notice.as_deref()
    }

    pub fn required_field_count(&self) -> usize {
        self.required_fields.len()
    }

    pub fn required_field_error(&self, name: &str) -> Option<&str> {
        self.required_fields
            .iter()
            .find(|f| f.def().name == name)
            .and_then(RequiredFieldEditor::error)
    }

    pub fn required_field_input(&self, name: &str) -> Option<&Entity<InputState>> {
        self.required_fields.iter().find_map(|f| match f {
            RequiredFieldEditor::Input { def, input, .. }
            | RequiredFieldEditor::List { def, input, .. }
                if def.name == name =>
            {
                Some(input)
            }
            _ => None,
        })
    }

    pub fn required_field_textarea(&self, name: &str) -> Option<&Entity<TextareaState>> {
        self.required_fields.iter().find_map(|f| match f {
            RequiredFieldEditor::Text { def, textarea, .. } if def.name == name => Some(textarea),
            _ => None,
        })
    }

    pub fn set_required_bool(&mut self, name: &str, val: bool, cx: &mut Context<Self>) {
        if let Some(RequiredFieldEditor::Bool { value, error, .. }) = self
            .required_fields
            .iter_mut()
            .find(|f| f.def().name == name)
        {
            *value = Some(val);
            *error = None;
            self.form_error = None;
            cx.notify();
        }
    }

    pub fn set_required_enum(&mut self, name: &str, val: &str, cx: &mut Context<Self>) {
        if let Some(RequiredFieldEditor::Enum {
            value,
            expanded,
            error,
            ..
        }) = self
            .required_fields
            .iter_mut()
            .find(|f| f.def().name == name)
        {
            *value = Some(val.to_string());
            *expanded = false;
            *error = None;
            self.form_error = None;
            cx.notify();
        }
    }

    fn pick_required_enum(
        &mut self,
        name: &str,
        val: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_required_enum(name, val, cx);
        if let Some(RequiredFieldEditor::Enum { focus_handle, .. }) =
            self.required_fields.iter().find(|f| f.def().name == name)
        {
            focus_handle.focus(window, cx);
        }
    }

    fn collapse_expanded_required_enum(&mut self) -> Option<FocusHandle> {
        for field in &mut self.required_fields {
            if let RequiredFieldEditor::Enum {
                expanded,
                focus_handle,
                ..
            } = field
                && *expanded
            {
                *expanded = false;
                return Some(focus_handle.clone());
            }
        }
        None
    }

    fn close_popover(&mut self, restore_focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(popover) = self.active_popover.take() {
            if restore_focus {
                let handle = match popover {
                    CreatePopover::Project => &self.project_pill_focus,
                    CreatePopover::State => &self.state_pill_focus,
                    CreatePopover::Priority => &self.priority_pill_focus,
                    CreatePopover::Due => &self.due_pill_focus,
                    CreatePopover::Tags => &self.tags_pill_focus,
                };
                handle.focus(window, cx);
            }
            cx.notify();
        }
    }

    pub fn set_literal(&mut self, literal: bool, cx: &mut Context<Self>) {
        self.literal = literal;
        self.refresh_shorthand_preview(cx);
        self.title_error = None;
        cx.notify();
    }

    pub fn set_no_due(&mut self, no_due: bool, cx: &mut Context<Self>) {
        self.no_due = no_due;
        self.refresh_due_preview(cx);
        cx.notify();
    }

    pub fn use_default_due(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.no_due = false;
        self.due_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.refresh_due_preview(cx);
        cx.notify();
    }

    pub fn set_create_more(&mut self, create_more: bool, cx: &mut Context<Self>) {
        self.create_more = create_more;
        cx.notify();
    }

    pub fn select_project_by_id(
        &mut self,
        project_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(idx) = self.projects.iter().position(|p| p.id == project_id) {
            self.select_project(idx, window, cx);
        }
    }

    pub fn handle_create_success_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.is_submitting = false;
        self.close_question(window, cx);
        self.close_modal(window, cx);
    }

    pub fn handle_create_success_keep_open(
        &mut self,
        created_key: &str,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_submitting = false;
        self.pending_more_draft = None;
        self.close_question(window, cx);
        self.clear_form_fields(focus, window, cx);
        self.status_notice = Some(format!(
            "Created {created_key}. Unsaved failed drafts remain below."
        ));
        cx.notify();
    }

    pub fn handle_create_success_more(
        &mut self,
        created_key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_submitting = false;
        self.pending_more_draft = None;
        self.close_question(window, cx);
        self.form_error = None;
        self.status_notice = Some(format!("Created {created_key}"));
        cx.notify();
    }

    pub fn handle_create_error(
        &mut self,
        err: String,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_submitting = false;
        self.status_notice = None;
        let may_focus = focus && self.question.is_none();
        if let Some(sent) = self.pending_more_draft.take() {
            if !self.has_form_text(cx) {
                match self.can_restore_into_project(&sent.project_id) {
                    Ok(project_idx) => {
                        self.apply_snapshot(sent, project_idx, may_focus, window, cx);
                        self.form_error = Some(err);
                    }
                    Err(unavailable) => {
                        self.failed_more_drafts.push(FailedCreateDraft {
                            snapshot: sent,
                            error: err,
                        });
                        self.form_error = Some(unavailable);
                    }
                }
            } else {
                let draft_name = if sent.title.trim().is_empty() {
                    "untitled draft".to_string()
                } else {
                    sent.title.clone()
                };
                self.form_error = Some(format!("Failed to create {draft_name}: {err}"));
                self.failed_more_drafts.push(FailedCreateDraft {
                    snapshot: sent,
                    error: err,
                });
            }
        } else {
            self.form_error = Some(err);
        }
        cx.notify();
    }

    fn selected_project(&self) -> &CreateProjectOption {
        &self.projects[self.selected_project_idx]
    }

    fn select_project(&mut self, mut idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if idx >= self.projects.len() {
            return;
        }
        let prev_default = self.projects[self.selected_project_idx]
            .config
            .as_ref()
            .map(|c| c.priorities.default_priority())
            .unwrap_or(Priority::Normal);
        if let Some(retained_id) = self.retained_unavailable_project.as_deref()
            && self.projects[idx].id != retained_id
            && let Some(removed_idx) = self.projects.iter().position(|p| p.id == retained_id)
        {
            self.projects.remove(removed_idx);
            if removed_idx < idx {
                idx -= 1;
            }
            self.retained_unavailable_project = None;
        }
        self.selected_project_idx = idx;
        if self
            .parent
            .as_ref()
            .is_some_and(|p| p.project_id != self.projects[idx].id)
        {
            self.parent = None;
        }
        self.state = self.projects[idx]
            .config
            .as_ref()
            .map(|c| c.workflow.initial.clone())
            .unwrap_or_else(|| "todo".to_string());
        self.priority = match self.projects[idx].config.as_ref().map(|c| &c.priorities) {
            Some(p) if self.priority != prev_default => p
                .resolve(self.priority.as_str())
                .unwrap_or_else(|| p.default_priority()),
            Some(p) => p.default_priority(),
            None => Priority::Normal,
        };
        self.active_popover = None;
        self.form_error = None;
        self.rebuild_required_fields(window, cx);
        self.refresh_due_preview(cx);
        cx.notify();
    }

    fn rebuild_required_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.required_fields.clear();
        self._field_subscriptions.clear();

        let defs: Vec<FieldDef> = self
            .selected_project()
            .config
            .as_ref()
            .map(|cfg| cfg.fields.iter().filter(|f| f.required).cloned().collect())
            .unwrap_or_default();

        for (idx, def) in defs.into_iter().enumerate() {
            let mut editor = match &def.ty {
                FieldType::Str
                | FieldType::Int
                | FieldType::Float
                | FieldType::Date
                | FieldType::DateTime => {
                    let placeholder = field_placeholder(&def.ty);
                    let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
                    self._field_subscriptions.push(cx.subscribe_in(
                        &input,
                        window,
                        move |this, state, event: &InputEvent, window, cx| match event {
                            InputEvent::Focus => {
                                let window_id = window.window_handle().window_id();
                                this.registry.update(cx, |reg, _| reg.interrupt(window_id));
                            }
                            InputEvent::Change => {
                                let raw = state.read(cx).value().to_string();
                                if let Some(RequiredFieldEditor::Input { def, error, .. }) =
                                    this.required_fields.get_mut(idx)
                                {
                                    *error = if raw.trim().is_empty() {
                                        None
                                    } else {
                                        parse_field_input(def, &raw).err()
                                    };
                                }
                                this.form_error = None;
                                cx.notify();
                            }
                            InputEvent::PressEnter {
                                secondary: true, ..
                            } => {
                                this.submit(window, cx);
                            }
                            InputEvent::PressEnter { .. } | InputEvent::Blur => {}
                        },
                    ));
                    RequiredFieldEditor::Input {
                        def,
                        input,
                        error: None,
                    }
                }
                FieldType::Text => {
                    let textarea =
                        cx.new(|cx| TextareaState::new(window, cx).placeholder("Enter text…"));
                    self._field_subscriptions.push(cx.subscribe_in(
                        &textarea,
                        window,
                        move |this, state, event: &InputEvent, window, cx| match event {
                            InputEvent::Focus => {
                                let window_id = window.window_handle().window_id();
                                this.registry.update(cx, |reg, _| reg.interrupt(window_id));
                            }
                            InputEvent::Change => {
                                let raw = state.read(cx).value().to_string();
                                if let Some(RequiredFieldEditor::Text { def, error, .. }) =
                                    this.required_fields.get_mut(idx)
                                {
                                    *error = if raw.trim().is_empty() {
                                        None
                                    } else {
                                        parse_field_input(def, &raw).err()
                                    };
                                }
                                this.form_error = None;
                                cx.notify();
                            }
                            InputEvent::PressEnter {
                                secondary: true, ..
                            } => {
                                this.submit(window, cx);
                            }
                            InputEvent::PressEnter { .. } | InputEvent::Blur => {}
                        },
                    ));
                    RequiredFieldEditor::Text {
                        def,
                        textarea,
                        error: None,
                    }
                }
                FieldType::Bool => RequiredFieldEditor::Bool {
                    def,
                    value: None,
                    error: None,
                },
                FieldType::Enum(options) => RequiredFieldEditor::Enum {
                    options: options.clone(),
                    def,
                    value: None,
                    expanded: false,
                    error: None,
                    focus_handle: cx.focus_handle(),
                },
                FieldType::ListStr => {
                    let input = cx.new(|cx| {
                        InputState::new(window, cx).placeholder("Add item(s), comma-separated")
                    });
                    self._field_subscriptions.push(cx.subscribe_in(
                        &input,
                        window,
                        move |this, state, event: &InputEvent, window, cx| match event {
                            InputEvent::Focus => {
                                let window_id = window.window_handle().window_id();
                                this.registry.update(cx, |reg, _| reg.interrupt(window_id));
                            }
                            InputEvent::Change => {
                                let raw = state.read(cx).value().to_string();
                                if let Some(RequiredFieldEditor::List { def, error, .. }) =
                                    this.required_fields.get_mut(idx)
                                {
                                    *error = if raw.trim().is_empty() {
                                        None
                                    } else {
                                        parse_field_input(def, &raw).err()
                                    };
                                }
                                this.form_error = None;
                                cx.notify();
                            }
                            InputEvent::PressEnter {
                                secondary: true, ..
                            } => {
                                this.submit(window, cx);
                            }
                            InputEvent::PressEnter { .. } | InputEvent::Blur => {}
                        },
                    ));
                    RequiredFieldEditor::List {
                        def,
                        input,
                        error: None,
                    }
                }
            };
            if editor.def().default.is_some() {
                editor.reset(window, cx);
            }
            self.required_fields.push(editor);
        }
    }

    fn refresh_shorthand_preview(&mut self, cx: &App) {
        let raw = self.title_input.read(cx).value().to_string();
        if raw.trim().is_empty() {
            self.shorthand_preview = Ok((String::new(), String::new(), Vec::new()));
            return;
        }
        self.shorthand_preview = parse_message(&raw, self.literal).map(|(title, desc, tt, dt)| {
            let mut tags = Vec::new();
            for tag in tt.into_iter().chain(dt) {
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
            (title, desc, tags)
        });
    }

    fn refresh_due_preview(&mut self, cx: &App) {
        let raw = self.due_input.read(cx).value().to_string();
        let explicit = {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then_some(trimmed.to_string())
        };
        let proj_default = self
            .selected_project()
            .config
            .as_ref()
            .and_then(|c| c.defaults.due.as_deref());
        let selected = select_due_for_new_task(
            explicit.as_deref(),
            self.no_due,
            proj_default,
            self.global_due_default.as_deref(),
        );
        self.due_preview = match selected {
            None => Ok(None),
            Some(spec) => {
                let is_default = explicit.is_none();
                resolve_due(spec, self.today)
                    .map(|date| Some((date, is_default)))
                    .map_err(|e| e.to_string())
            }
        };
    }

    fn add_input_tag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let raw = self.tag_input.read(cx).value().to_string();
        if raw.trim().is_empty() {
            return true;
        }
        match parse_tag(&raw) {
            Ok(tag) => {
                self.selected_tags.insert(tag);
                self.tag_error = None;
                self.tag_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                cx.notify();
                true
            }
            Err(err) => {
                self.tag_error = Some(err);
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

    fn toggle_popover(
        &mut self,
        popover: CreatePopover,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_popover == Some(popover) {
            self.active_popover = None;
        } else {
            self.active_popover = Some(popover);
            match popover {
                CreatePopover::Due => {
                    self.due_input.update(cx, |s, cx| s.focus(window, cx));
                }
                CreatePopover::Tags => {
                    self.tag_input.update(cx, |s, cx| s.focus(window, cx));
                }
                CreatePopover::Project | CreatePopover::State | CreatePopover::Priority => {}
            }
        }
        cx.notify();
    }

    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_submitting {
            return;
        }
        self.status_notice = None;
        self.form_error = None;

        let project = self.selected_project().clone();
        if project.config.is_none() {
            self.form_error = Some(
                project
                    .error
                    .unwrap_or_else(|| format!("Project `{}` failed to load config.", project.id)),
            );
            cx.notify();
            return;
        }

        if !self.add_input_tag(window, cx) {
            self.active_popover = Some(CreatePopover::Tags);
            cx.notify();
            return;
        }

        let raw_title = self.title_input.read(cx).value().to_string();
        match parse_message(&raw_title, self.literal) {
            Ok((parsed_title, _, _, _)) => {
                if parsed_title.trim().is_empty() {
                    self.title_error = Some("task title must not be empty".to_string());
                    self.focus_title(window, cx);
                    cx.notify();
                    return;
                }
                if let Err(err) = check_title(&parsed_title) {
                    self.title_error = Some(err);
                    self.focus_title(window, cx);
                    cx.notify();
                    return;
                }
                self.title_error = None;
            }
            Err(err) => {
                self.title_error = Some(err);
                self.focus_title(window, cx);
                cx.notify();
                return;
            }
        }

        self.refresh_due_preview(cx);
        if let Err(err) = &self.due_preview {
            self.form_error = Some(format!("Due date: {err}"));
            self.active_popover = Some(CreatePopover::Due);
            cx.notify();
            return;
        }

        let mut fields = BTreeMap::new();
        let mut first_field_err = None;
        for idx in 0..self.required_fields.len() {
            let parsed = self.required_fields[idx].parse_value(cx);
            match parsed {
                Ok(val) => {
                    let name = self.required_fields[idx].def().name.clone();
                    self.required_fields[idx].set_error(None);
                    fields.insert(name, val);
                }
                Err(err) => {
                    let def_name = self.required_fields[idx].def().name.clone();
                    let label = self
                        .selected_project()
                        .config
                        .as_ref()
                        .and_then(|cfg| {
                            crate::views::qualified_display_name_map(cfg)
                                .get(&def_name)
                                .cloned()
                        })
                        .unwrap_or(def_name.clone());
                    self.required_fields[idx].set_error(Some(err.clone()));
                    if first_field_err.is_none() {
                        first_field_err = Some(format!("{label}: {err}"));
                    }
                }
            }
        }
        if let Some(err) = first_field_err {
            self.form_error = Some(err);
            cx.notify();
            return;
        }

        let raw_due = self.due_input.read(cx).value().to_string();
        let due = (!self.no_due && !raw_due.trim().is_empty()).then(|| raw_due.trim().to_string());
        let body = self.body_textarea.read(cx).value().to_string();

        let draft = CreateDraft {
            uid: None,
            parent: self.parent.as_ref().map(|p| p.uid.clone()),
            title: raw_title,
            body,
            literal: self.literal,
            state: Some(self.state.clone()),
            due,
            no_due: self.no_due,
            priority: Some(self.priority.clone()),
            tags: self.selected_tags.iter().cloned().collect(),
            fields,
        };

        if self.create_more {
            self.pending_more_draft = Some(self.capture_snapshot(cx));
            let may_focus = self.question.is_none();
            self.clear_form_fields(may_focus, window, cx);
        } else if self.modal_focus.contains_focused(window, cx) {
            self.cancel_btn_focus.focus(window, cx);
        }
        self.is_submitting = true;
        cx.notify();
        (self.on_submit)(project.id, draft, self.create_more, window, cx);
    }

    // Asks first when the form holds something the user typed. Stays while a task is being created,
    // because the text is needed again if that fails.
    pub fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_submitting {
            return;
        }
        if !self.has_text(cx) {
            self.close_modal(window, cx);
            return;
        }
        if self.question.is_some() {
            return;
        }
        let (weak_answer, weak_dismiss) = (cx.weak_entity(), cx.weak_entity());
        self.question = Some(open_leave_dialog(
            self.registry.clone(),
            self.palette,
            (Leave::NewTask, LeaveStep::Unsaved),
            move |answer, window, cx| {
                let _ = weak_answer.update(cx, |this, cx| this.answer(answer, window, cx));
            },
            Rc::new(move |cx| {
                let weak = weak_dismiss.clone();
                cx.defer(move |cx| {
                    let _ = weak.update(cx, |this, _| this.question = None);
                });
            }),
            window,
            cx,
        ));
    }

    pub fn question(&self) -> Option<&Entity<LeaveDialog>> {
        self.question.as_ref().map(|(view, _)| view)
    }

    fn answer(&mut self, answer: LeaveAnswer, window: &mut Window, cx: &mut Context<Self>) {
        self.close_question(window, cx);
        match answer {
            LeaveAnswer::Stay => {}
            LeaveAnswer::Save => self.submit(window, cx),
            LeaveAnswer::LeaveAnyway => self.close_modal(window, cx),
        }
    }

    fn close_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, close)) = self.question.take() {
            close(window, cx);
        }
    }

    fn close_modal(&self, window: &mut Window, cx: &mut App) {
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
    }

    fn render_project_pill(&self, palette: &CadetPalette, cx: &Context<Self>) -> AnyElement {
        let proj = self.selected_project();
        let open = self.active_popover == Some(CreatePopover::Project);
        let weak = cx.weak_entity();
        accessible_disclosure_with_focus(
            h_flex().id("create-project-pill"),
            &self.project_pill_focus,
            format!("Project: {}", proj.name),
            open,
            true,
            palette,
            move |window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.toggle_popover(CreatePopover::Project, window, cx);
                });
            },
        )
        .h(px(26.))
        .px(px(8.))
        .gap(px(6.))
        .items_center()
        .rounded(px(5.))
        .border_1()
        .border_color(if open { palette.accent } else { palette.border })
        .bg(if open {
            palette.surface_selected
        } else {
            palette.surface
        })
        .hover(|s| s.bg(palette.surface_hover))
        .child(project_monogram(
            &proj.id,
            &proj.prefix,
            palette.is_dark,
            14.,
        ))
        .child(
            div()
                .max_w(px(180.))
                .truncate()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text_primary)
                .child(proj.name.clone()),
        )
        .child(svg_icon("icons/chevron-down.svg", 11., palette.text_muted))
        .into_any_element()
    }

    fn render_shorthand_preview(&self, palette: &CadetPalette) -> Option<AnyElement> {
        if self.literal {
            return None;
        }
        match &self.shorthand_preview {
            Ok((_, desc, tags)) if !tags.is_empty() || !desc.is_empty() => Some(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap(px(6.))
                    .items_center()
                    .children(tags.iter().enumerate().map(|(idx, tag)| {
                        accessible_label_node(
                            format!("create-shorthand-tag-{idx}-{tag}"),
                            format!("#{tag}"),
                        )
                        .px(px(6.))
                        .py(px(1.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(palette.accent.alpha(0.35))
                        .bg(palette.accent_muted)
                        .text_size(px(11.))
                        .text_color(palette.text_primary)
                    }))
                    .when(!desc.is_empty(), |el| {
                        el.child(
                            accessible_label_node(
                                "create-shorthand-desc",
                                format!("Description: {desc}"),
                            )
                            .max_w(px(360.))
                            .truncate()
                            .text_size(px(11.))
                            .text_color(palette.text_muted),
                        )
                    })
                    .into_any_element(),
            ),
            Err(err) if self.title_error.is_none() => Some(
                live_status("create-shorthand-warning", err.clone())
                    .text_size(px(11.))
                    .text_color(palette.warning)
                    .into_any_element(),
            ),
            _ => None,
        }
    }

    fn render_property_bar(&self, palette: &CadetPalette, cx: &Context<Self>) -> AnyElement {
        let cfg = self.selected_project().config.as_ref();
        let state_cat = state_status_category(&self.state, false, cfg);
        let weak_state = cx.weak_entity();
        let weak_prio = cx.weak_entity();
        let weak_due = cx.weak_entity();
        let weak_tags = cx.weak_entity();

        let (due_label, due_color) = if self.no_due {
            ("No due".to_string(), palette.text_muted)
        } else {
            match &self.due_preview {
                Ok(Some((date, is_default))) => {
                    let pretty = format_due_label(date, self.today);
                    let text = if *is_default {
                        format!("{pretty} (default)")
                    } else {
                        pretty
                    };
                    (text, palette.text_primary)
                }
                Ok(None) => ("Due".to_string(), palette.text_muted),
                Err(_) => ("Invalid due".to_string(), palette.danger),
            }
        };

        let tag_label = if self.selected_tags.is_empty() {
            "Tags".to_string()
        } else {
            format!("Tags ({})", self.selected_tags.len())
        };
        let tag_aria = if self.selected_tags.is_empty() {
            "Tags: none".to_string()
        } else {
            format!("Tags: {} selected", self.selected_tags.len())
        };

        h_flex()
            .w_full()
            .flex_wrap()
            .gap(px(6.))
            .items_center()
            .child(pill_button(
                "create-state-pill",
                &self.state_pill_focus,
                format!("State: {}", self.state),
                self.active_popover == Some(CreatePopover::State),
                palette,
                status_glyph(state_cat, palette, 12.),
                self.state.clone(),
                palette.text_primary,
                move |window, cx| {
                    let _ = weak_state.update(cx, |this, cx| {
                        this.toggle_popover(CreatePopover::State, window, cx);
                    });
                },
            ))
            .child({
                let priorities = self
                    .selected_project()
                    .config
                    .as_ref()
                    .map(|c| &c.priorities)
                    .unwrap_or_else(|| cadet_core::Priorities::standard());
                let prio_text = priority_label(&self.priority).to_string();
                pill_button(
                    "create-priority-pill",
                    &self.priority_pill_focus,
                    format!("Priority: {prio_text}"),
                    self.active_popover == Some(CreatePopover::Priority),
                    palette,
                    priority_icon(&self.priority, priorities, palette, 12.),
                    prio_text,
                    palette.text_primary,
                    move |window, cx| {
                        let _ = weak_prio.update(cx, |this, cx| {
                            this.toggle_popover(CreatePopover::Priority, window, cx);
                        });
                    },
                )
            })
            .child(pill_button(
                "create-due-pill",
                &self.due_pill_focus,
                format!("Due: {due_label}"),
                self.active_popover == Some(CreatePopover::Due),
                palette,
                svg_icon("icons/calendar.svg", 12., due_color).into_any_element(),
                due_label,
                due_color,
                move |window, cx| {
                    let _ = weak_due.update(cx, |this, cx| {
                        this.toggle_popover(CreatePopover::Due, window, cx);
                    });
                },
            ))
            .child(pill_button(
                "create-tags-pill",
                &self.tags_pill_focus,
                tag_aria,
                self.active_popover == Some(CreatePopover::Tags),
                palette,
                svg_icon("icons/tag.svg", 12., palette.text_secondary).into_any_element(),
                tag_label,
                if self.selected_tags.is_empty() {
                    palette.text_secondary
                } else {
                    palette.text_primary
                },
                move |window, cx| {
                    let _ = weak_tags.update(cx, |this, cx| {
                        this.toggle_popover(CreatePopover::Tags, window, cx);
                    });
                },
            ))
            .into_any_element()
    }

    fn render_active_popover(
        &self,
        palette: &CadetPalette,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let popover = self.active_popover?;
        let inner: AnyElement = match popover {
            CreatePopover::Project => v_flex()
                .id("create-project-options")
                .role(Role::ListBox)
                .aria_label("Projects")
                .aria_size_of_set(self.projects.len())
                .gap(px(2.))
                .children(self.projects.iter().enumerate().map(|(idx, proj)| {
                    let is_selected = idx == self.selected_project_idx;
                    let weak = cx.weak_entity();
                    let opt_label = if is_selected {
                        format!("{}, {}, current", proj.name, proj.prefix)
                    } else {
                        format!("{}, {}", proj.name, proj.prefix)
                    };
                    interactive_control(
                        h_flex().id(format!("create-project-opt-{idx}-{}", proj.id)),
                        Role::ListBoxOption,
                        opt_label,
                        true,
                        focus_ring(palette.accent),
                        move |_, window, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.select_project(idx, window, cx);
                                this.project_pill_focus.focus(window, cx);
                            });
                        },
                    )
                    .aria_selected(is_selected)
                    .aria_position_in_set(idx)
                    .h(px(30.))
                    .px(px(8.))
                    .gap(px(8.))
                    .items_center()
                    .rounded(px(5.))
                    .bg(if is_selected {
                        palette.surface_selected
                    } else {
                        palette.surface
                    })
                    .hover(|s| s.bg(palette.surface_hover))
                    .child(project_monogram(
                        &proj.id,
                        &proj.prefix,
                        palette.is_dark,
                        14.,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(palette.text_primary)
                            .child(proj.name.clone()),
                    )
                    .child(
                        div()
                            .font_family(palette.mono_font)
                            .text_size(px(11.))
                            .text_color(palette.text_muted)
                            .child(proj.prefix.clone()),
                    )
                }))
                .into_any_element(),
            CreatePopover::State => {
                let cfg = self.selected_project().config.as_ref();
                let states: Vec<String> = cfg
                    .map(|c| c.workflow.states.clone())
                    .unwrap_or_else(|| vec![self.state.clone()]);
                v_flex()
                    .id("create-state-options")
                    .role(Role::ListBox)
                    .aria_label("States")
                    .aria_size_of_set(states.len())
                    .gap(px(2.))
                    .children(states.into_iter().enumerate().map(|(idx, st)| {
                        let is_selected = st == self.state;
                        let cat = state_status_category(&st, false, cfg);
                        let st_click = st.clone();
                        let opt_label = if is_selected {
                            format!("{st}, current")
                        } else {
                            st.clone()
                        };
                        let weak = cx.weak_entity();
                        interactive_control(
                            h_flex().id(format!("create-state-opt-{idx}-{st}")),
                            Role::ListBoxOption,
                            opt_label,
                            true,
                            focus_ring(palette.accent),
                            move |_, window, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.state = st_click.clone();
                                    this.close_popover(true, window, cx);
                                });
                            },
                        )
                        .aria_selected(is_selected)
                        .aria_position_in_set(idx)
                        .h(px(28.))
                        .px(px(8.))
                        .gap(px(8.))
                        .items_center()
                        .rounded(px(5.))
                        .bg(if is_selected {
                            palette.surface_selected
                        } else {
                            palette.surface
                        })
                        .hover(|s| s.bg(palette.surface_hover))
                        .child(status_glyph(cat, palette, 13.))
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(12.))
                                .text_color(palette.text_primary)
                                .child(st),
                        )
                    }))
                    .into_any_element()
            }
            CreatePopover::Priority => {
                let priorities = self
                    .selected_project()
                    .config
                    .as_ref()
                    .map(|c| &c.priorities)
                    .unwrap_or_else(|| cadet_core::Priorities::standard());
                v_flex()
                    .id("create-priority-options")
                    .role(Role::ListBox)
                    .aria_label("Priorities")
                    .aria_size_of_set(priorities.values.len())
                    .gap(px(2.))
                    .children(priorities.values.iter().enumerate().map(|(idx, value)| {
                        let prio = Priority::from(value.clone());
                        let is_selected = prio == self.priority;
                        let label = priority_label(&prio);
                        let opt_label = if is_selected {
                            format!("{label}, current")
                        } else {
                            label.to_string()
                        };
                        let prio_click = prio.clone();
                        let weak = cx.weak_entity();
                        interactive_control(
                            h_flex().id(format!("create-priority-opt-{idx}-{label}")),
                            Role::ListBoxOption,
                            opt_label,
                            true,
                            focus_ring(palette.accent),
                            move |_, window, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.priority = prio_click.clone();
                                    this.close_popover(true, window, cx);
                                });
                            },
                        )
                        .aria_selected(is_selected)
                        .aria_position_in_set(idx)
                        .h(px(28.))
                        .px(px(8.))
                        .gap(px(8.))
                        .items_center()
                        .rounded(px(5.))
                        .bg(if is_selected {
                            palette.surface_selected
                        } else {
                            palette.surface
                        })
                        .hover(|s| s.bg(palette.surface_hover))
                        .child(priority_icon(&prio, priorities, palette, 13.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(palette.text_primary)
                                .child(label),
                        )
                    }))
                    .into_any_element()
            }
            CreatePopover::Due => {
                let weak_no_due = cx.weak_entity();
                let weak_clear = cx.weak_entity();
                v_flex()
                    .gap(px(8.))
                    .child(
                        Input::new(&self.due_input)
                            .aria_label("Due date")
                            .cleanable(true),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap(px(6.))
                            .items_center()
                            .children(["today", "tomorrow", "+7d"].iter().map(|&spec| {
                                let weak_preset = cx.weak_entity();
                                accessible_button(
                                    div().id(format!("create-due-preset-{spec}")),
                                    format!("Set due date to {spec}"),
                                    true,
                                    palette,
                                    move |window, cx| {
                                        let _ = weak_preset.update(cx, |this, cx| {
                                            this.no_due = false;
                                            this.due_input.update(cx, |s, cx| {
                                                s.set_value(spec, window, cx);
                                            });
                                            this.refresh_due_preview(cx);
                                            cx.notify();
                                        });
                                    },
                                )
                                .px(px(7.))
                                .py(px(3.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(palette.border)
                                .bg(palette.surface_elevated)
                                .text_size(px(11.))
                                .text_color(palette.text_secondary)
                                .hover(|s| s.bg(palette.surface_hover))
                                .child(spec)
                            }))
                            .child(
                                accessible_button(
                                    div().id("create-due-clear-btn"),
                                    "Use default due date",
                                    true,
                                    palette,
                                    move |window, cx| {
                                        let _ = weak_clear.update(cx, |this, cx| {
                                            this.use_default_due(window, cx);
                                        });
                                    },
                                )
                                .px(px(7.))
                                .py(px(3.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(palette.border)
                                .bg(palette.surface_elevated)
                                .text_size(px(11.))
                                .text_color(palette.text_muted)
                                .hover(|s| s.bg(palette.surface_hover))
                                .child("Use default"),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(control_scope(
                                        Switch::new("create-no-due-switch")
                                            .accessibility_label("No due date, skip default")
                                            .checked(self.no_due)
                                            .on_change(move |checked, _, cx| {
                                                let val = *checked;
                                                let _ = weak_no_due.update(cx, |this, cx| {
                                                    this.set_no_due(val, cx);
                                                });
                                            }),
                                    ))
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(palette.text_secondary)
                                            .child("No due (skip default)"),
                                    ),
                            )
                            .child(match &self.due_preview {
                                Ok(Some((resolved, is_default))) => live_status(
                                    "create-due-preview",
                                    if *is_default {
                                        format!("→ {resolved} (default)")
                                    } else {
                                        format!("→ {resolved}")
                                    },
                                )
                                .font_family(palette.mono_font)
                                .text_size(px(11.))
                                .text_color(palette.success)
                                .into_any_element(),
                                Ok(None) => live_status("create-due-preview", "No due date")
                                    .text_size(px(11.))
                                    .text_color(palette.text_muted)
                                    .into_any_element(),
                                Err(err) => live_alert("create-due-preview", err.clone())
                                    .text_size(px(11.))
                                    .text_color(palette.danger)
                                    .into_any_element(),
                            }),
                    )
                    .into_any_element()
            }
            CreatePopover::Tags => {
                let mut all_tags: BTreeSet<String> = self
                    .selected_project()
                    .existing_tags
                    .iter()
                    .cloned()
                    .collect();
                for tag in &self.selected_tags {
                    all_tags.insert(tag.clone());
                }
                v_flex()
                    .gap(px(6.))
                    .child(
                        Input::new(&self.tag_input)
                            .aria_label("Add tag")
                            .cleanable(true),
                    )
                    .when_some(self.tag_error.clone(), |el, err| {
                        el.child(
                            live_alert("create-tag-error", err)
                                .text_size(px(11.))
                                .text_color(palette.danger),
                        )
                    })
                    .when(!all_tags.is_empty(), |el| {
                        el.child(
                            h_flex()
                                .id("create-tags-options")
                                .role(Role::Group)
                                .aria_label("Tags")
                                .flex_wrap()
                                .gap(px(4.))
                                .children(all_tags.into_iter().enumerate().map(|(idx, tag)| {
                                    let checked = self.selected_tags.contains(&tag);
                                    let tag_click = tag.clone();
                                    let weak = cx.weak_entity();
                                    accessible_checkbox(
                                        h_flex().id(format!("create-tag-opt-{idx}-{tag}")),
                                        format!("#{tag}"),
                                        checked,
                                        true,
                                        palette,
                                        move |_, cx| {
                                            let _ = weak.update(cx, |this, cx| {
                                                this.toggle_tag(&tag_click, cx);
                                            });
                                        },
                                    )
                                    .h(px(24.))
                                    .px(px(7.))
                                    .gap(px(5.))
                                    .items_center()
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(if checked {
                                        palette.accent
                                    } else {
                                        palette.border
                                    })
                                    .bg(if checked {
                                        palette.accent_muted
                                    } else {
                                        palette.surface_elevated
                                    })
                                    .hover(|s| s.bg(palette.surface_hover))
                                    .when(checked, |el| {
                                        el.child(
                                            Icon::new(IconName::Check)
                                                .size(px(10.))
                                                .text_color(palette.accent),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(palette.text_primary)
                                            .child(format!("#{tag}")),
                                    )
                                })),
                        )
                    })
                    .into_any_element()
            }
        };

        Some(
            div()
                .w_full()
                .p(px(8.))
                .rounded(px(6.))
                .border_1()
                .border_color(palette.border)
                .bg(palette.surface)
                .child(inner)
                .into_any_element(),
        )
    }

    fn render_required_fields(
        &self,
        palette: &CadetPalette,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if self.required_fields.is_empty() {
            return None;
        }
        let labels = self
            .selected_project()
            .config
            .as_ref()
            .map(crate::views::qualified_display_name_map);
        Some(
            v_flex()
                .w_full()
                .p(px(10.))
                .gap(px(10.))
                .rounded(px(6.))
                .border_1()
                .border_color(palette.border_subtle)
                .bg(palette.surface)
                .child(
                    accessible_heading(
                        "create-required-fields-heading",
                        2,
                        "Required Custom Fields",
                    )
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text_muted),
                )
                .children(self.required_fields.iter().enumerate().map(|(idx, field)| {
                    let def_name = field.def().name.clone();
                    render_required_field(
                        idx,
                        field,
                        labels
                            .as_ref()
                            .and_then(|map| map.get(&def_name))
                            .map_or(def_name.as_str(), |label| label.as_str()),
                        palette,
                        cx,
                    )
                }))
                .into_any_element(),
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn pill_button(
    id: &'static str,
    focus: &FocusHandle,
    aria_label: String,
    active: bool,
    palette: &CadetPalette,
    icon: AnyElement,
    label: String,
    text_color: gpui::Hsla,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    accessible_disclosure_with_focus(
        h_flex().id(id),
        focus,
        aria_label,
        active,
        true,
        palette,
        on_click,
    )
    .h(px(26.))
    .px(px(8.))
    .gap(px(5.))
    .items_center()
    .rounded(px(5.))
    .border_1()
    .border_color(if active {
        palette.accent
    } else {
        palette.border
    })
    .bg(if active {
        palette.surface_selected
    } else {
        palette.surface
    })
    .hover(|s| s.bg(palette.surface_hover))
    .child(icon)
    .child(div().text_size(px(12.)).text_color(text_color).child(label))
    .into_any_element()
}

fn render_required_field(
    idx: usize,
    field: &RequiredFieldEditor,
    display_label: &str,
    palette: &CadetPalette,
    cx: &Context<QuickCreateView>,
) -> AnyElement {
    let def = field.def();
    let name = def.name.clone();
    let label = display_label.to_string();
    let field_aria_label = format!("{label}, required");
    let type_label = match &def.ty {
        FieldType::Str => "str",
        FieldType::Text => "text",
        FieldType::Int => "int",
        FieldType::Float => "float",
        FieldType::Date => "date",
        FieldType::DateTime => "datetime",
        FieldType::Bool => "bool",
        FieldType::Enum(_) => "enum",
        FieldType::ListStr => "list",
    };

    let control: AnyElement = match field {
        RequiredFieldEditor::Input { input, .. } | RequiredFieldEditor::List { input, .. } => {
            Input::new(input)
                .aria_label(field_aria_label)
                .into_any_element()
        }
        RequiredFieldEditor::Text { textarea, .. } => wrap_tab_traversable_textarea(
            format!("create-req-text-{idx}-{name}"),
            Textarea::new(textarea)
                .aria_label(field_aria_label)
                .h(px(64.)),
        )
        .into_any_element(),
        RequiredFieldEditor::Bool { value, .. } => {
            let name_true = name.clone();
            let name_false = name.clone();
            let weak_true = cx.weak_entity();
            let weak_false = cx.weak_entity();
            h_flex()
                .id(format!("create-req-bool-group-{idx}-{name}"))
                .role(Role::RadioGroup)
                .aria_label(field_aria_label)
                .gap(px(6.))
                .child(bool_choice_pill(
                    format!("create-req-bool-{idx}-{name}-true"),
                    format!("{label}: True"),
                    "True",
                    *value == Some(true),
                    palette,
                    move |cx| {
                        let _ = weak_true.update(cx, |this, cx| {
                            this.set_required_bool(&name_true, true, cx);
                        });
                    },
                ))
                .child(bool_choice_pill(
                    format!("create-req-bool-{idx}-{name}-false"),
                    format!("{label}: False"),
                    "False",
                    *value == Some(false),
                    palette,
                    move |cx| {
                        let _ = weak_false.update(cx, |this, cx| {
                            this.set_required_bool(&name_false, false, cx);
                        });
                    },
                ))
                .into_any_element()
        }
        RequiredFieldEditor::Enum {
            options,
            value,
            expanded,
            focus_handle,
            ..
        } => {
            let weak_toggle = cx.weak_entity();
            let display = value.clone().unwrap_or_else(|| "Choose…".into());
            v_flex()
                .gap(px(4.))
                .child(
                    accessible_disclosure_with_focus(
                        h_flex().id(format!("create-req-enum-{idx}-{name}")),
                        focus_handle,
                        format!("{field_aria_label}: {display}"),
                        *expanded,
                        true,
                        palette,
                        move |_, cx| {
                            let _ = weak_toggle.update(cx, |this, cx| {
                                if let Some(RequiredFieldEditor::Enum { expanded, .. }) =
                                    this.required_fields.get_mut(idx)
                                {
                                    *expanded = !*expanded;
                                    cx.notify();
                                }
                            });
                        },
                    )
                    .h(px(28.))
                    .w_full()
                    .px(px(8.))
                    .items_center()
                    .justify_between()
                    .rounded(px(5.))
                    .border_1()
                    .border_color(palette.border)
                    .bg(palette.surface_elevated)
                    .hover(|s| s.bg(palette.surface_hover))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(if value.is_some() {
                                palette.text_primary
                            } else {
                                palette.text_muted
                            })
                            .child(display),
                    )
                    .child(svg_icon(
                        "icons/chevron-down.svg",
                        12.,
                        palette.text_muted,
                    )),
                )
                .when(*expanded, |el| {
                    el.child(
                        h_flex()
                            .id(format!("create-req-enum-opts-{idx}-{name}"))
                            .role(Role::ListBox)
                            .aria_label(format!("{label} options"))
                            .aria_size_of_set(options.len())
                            .flex_wrap()
                            .gap(px(4.))
                            .children(options.iter().enumerate().map(|(opt_idx, opt)| {
                                let selected = value.as_ref() == Some(opt);
                                let name_opt = name.clone();
                                let opt_val = opt.clone();
                                let opt_label = if selected {
                                    format!("{opt}, current")
                                } else {
                                    opt.clone()
                                };
                                let weak_opt = cx.weak_entity();
                                interactive_control(
                                    div().id(format!(
                                        "create-req-enum-{idx}-{name}-opt-{opt_idx}-{opt}"
                                    )),
                                    Role::ListBoxOption,
                                    opt_label,
                                    true,
                                    focus_ring(palette.accent),
                                    move |_, window, cx| {
                                        let _ = weak_opt.update(cx, |this, cx| {
                                            this.pick_required_enum(
                                                &name_opt, &opt_val, window, cx,
                                            );
                                        });
                                    },
                                )
                                .aria_selected(selected)
                                .aria_position_in_set(opt_idx)
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(if selected {
                                    palette.accent
                                } else {
                                    palette.border
                                })
                                .bg(if selected {
                                    palette.accent_muted
                                } else {
                                    palette.surface_elevated
                                })
                                .text_size(px(11.))
                                .text_color(palette.text_primary)
                                .hover(|s| s.bg(palette.surface_hover))
                                .child(opt.clone())
                            })),
                    )
                })
                .into_any_element()
        }
    };

    v_flex()
        .id(format!("create-req-field-row-{idx}-{name}"))
        .w_full()
        .gap(px(4.))
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .gap(px(4.))
                        .items_center()
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.text_secondary)
                                .child(label.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(palette.danger)
                                .child("*"),
                        ),
                )
                .child(
                    div()
                        .font_family(palette.mono_font)
                        .text_size(px(10.))
                        .text_color(palette.text_muted)
                        .child(type_label),
                ),
        )
        .child(control)
        .when_some(field.error(), |el, err| {
            el.child(
                live_alert(
                    format!("create-req-field-error-{idx}-{name}"),
                    err.to_string(),
                )
                .text_size(px(11.))
                .text_color(palette.danger),
            )
        })
        .into_any_element()
}

fn bool_choice_pill(
    id: String,
    aria_label: String,
    label: &'static str,
    selected: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut App) + 'static,
) -> AnyElement {
    interactive_control(
        div().id(id),
        Role::RadioButton,
        aria_label,
        true,
        focus_ring(palette.accent),
        move |_, _, cx| on_click(cx),
    )
    .aria_toggled(if selected {
        Toggled::True
    } else {
        Toggled::False
    })
    .h(px(26.))
    .px(px(10.))
    .rounded(px(5.))
    .border_1()
    .border_color(if selected {
        palette.accent
    } else {
        palette.border
    })
    .bg(if selected {
        palette.accent_muted
    } else {
        palette.surface_elevated
    })
    .flex()
    .items_center()
    .text_size(px(12.))
    .font_weight(if selected {
        FontWeight::MEDIUM
    } else {
        FontWeight::NORMAL
    })
    .text_color(if selected {
        palette.text_primary
    } else {
        palette.text_secondary
    })
    .hover(|s| s.bg(palette.surface_hover))
    .child(label)
    .into_any_element()
}

impl Render for QuickCreateView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.refocus_title {
            self.refocus_title = false;
            self.focus_title(window, cx);
        }
        let palette = self.palette;
        let weak_keys = cx.weak_entity();
        let weak_literal = cx.weak_entity();
        let weak_more = cx.weak_entity();
        let weak_cancel = cx.weak_entity();
        let weak_submit = cx.weak_entity();
        let shorthand_preview = self.render_shorthand_preview(&palette);
        let active_popover = self.render_active_popover(&palette, cx);
        let required_fields = self.render_required_fields(&palette, cx);

        let weak_cancel_action = cx.weak_entity();
        v_flex()
            .id("quick-create-modal")
            .role(Role::Group)
            .aria_label("New Task")
            .track_focus(&self.modal_focus)
            .w_full()
            .p(px(14.))
            .gap(px(12.))
            .capture_action::<DialogCancel>(move |_, window, cx| {
                let handled = weak_cancel_action
                    .update(cx, |this, cx| {
                        if this.active_popover.is_some() {
                            this.close_popover(true, window, cx);
                            true
                        } else if let Some(focus) = this.collapse_expanded_required_enum() {
                            focus.focus(window, cx);
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if handled {
                    cx.stop_propagation();
                }
            })
            .on_key_down(move |event, window, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    let _ = weak_keys.update(cx, |this, cx| {
                        if this.active_popover.is_some() {
                            this.close_popover(true, window, cx);
                        } else if let Some(focus) = this.collapse_expanded_required_enum() {
                            focus.focus(window, cx);
                            cx.notify();
                        } else {
                            this.cancel(window, cx);
                        }
                    });
                    cx.stop_propagation();
                } else if event.keystroke.key == "enter"
                    && (event.keystroke.modifiers.platform || event.keystroke.modifiers.control)
                {
                    let _ = weak_keys.update(cx, |this, cx| {
                        this.submit(window, cx);
                    });
                    cx.stop_propagation();
                }
            })
            .child(
                v_flex()
                    .id("quick-create-scroll")
                    .w_full()
                    .max_h(px(460.))
                    .overflow_y_scroll()
                    .gap(px(10.))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(self.render_project_pill(&palette, cx))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(palette.text_muted)
                                            .child("Literal title"),
                                    )
                                    .child(control_scope(
                                        Switch::new("create-literal-toggle")
                                            .accessibility_label("Literal title")
                                            .checked(self.literal)
                                            .on_change(move |checked, _, cx| {
                                                let val = *checked;
                                                let _ = weak_literal.update(cx, |this, cx| {
                                                    this.set_literal(val, cx);
                                                });
                                            }),
                                    )),
                            ),
                    )
                    .when_some(self.parent.as_ref(), |el, parent| {
                        let weak = cx.weak_entity();
                        let parent_key = crate::task_changes::task_number_label(&parent.key);
                        let parent_aria_key = super::sync::task_key_accessible_name(&parent.key);
                        let remove_parent_aria = if parent.key.number == 0 {
                            format!("Remove parent {}", parent.title)
                        } else {
                            format!("Remove parent {}", parent.key)
                        };
                        el.child(
                            h_flex()
                                .gap(px(8.))
                                .items_center()
                                .text_size(px(12.))
                                .child(div().text_color(palette.text_muted).child("Parent"))
                                .child(
                                    div()
                                        .id("create-parent-label")
                                        .role(Role::Label)
                                        .aria_value(format!(
                                            "Parent: {parent_aria_key}, {}",
                                            parent.title
                                        ))
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .child(format!("{parent_key}  {}", parent.title)),
                                )
                                .child(crate::views::subtasks::button_with_aria(
                                    "create-remove-parent",
                                    "Remove",
                                    remove_parent_aria,
                                    !self.is_submitting,
                                    None,
                                    &palette,
                                    move |window, cx| {
                                        let _ = weak.update(cx, |form, cx| {
                                            form.parent = None;
                                            form.focus_title(window, cx);
                                            cx.notify();
                                        });
                                    },
                                )),
                        )
                    })
                    .child(
                        v_flex()
                            .gap(px(4.))
                            .child(
                                Input::new(&self.title_input)
                                    .aria_label("Task title")
                                    .cleanable(true),
                            )
                            .when_some(self.title_error.clone(), |el, err| {
                                el.child(
                                    live_alert("create-title-error", err)
                                        .text_size(px(11.))
                                        .text_color(palette.danger),
                                )
                            })
                            .when_some(shorthand_preview, |el, preview| el.child(preview)),
                    )
                    .child(wrap_tab_traversable_textarea(
                        "create-body-textarea",
                        Textarea::new(&self.body_textarea)
                            .aria_label("Task description")
                            .h(px(88.)),
                    ))
                    .child(self.render_property_bar(&palette, cx))
                    .when_some(active_popover, |el, pop| el.child(pop))
                    .when_some(required_fields, |el, fields| el.child(fields))
                    .when_some(self.status_notice.clone(), |el, msg| {
                        el.child(
                            h_flex()
                                .px(px(8.))
                                .py(px(6.))
                                .gap(px(6.))
                                .items_center()
                                .rounded(px(5.))
                                .border_1()
                                .border_color(palette.success.alpha(0.4))
                                .bg(palette.success.alpha(0.12))
                                .child(svg_icon("icons/circle-check.svg", 13., palette.success))
                                .child(
                                    live_status("create-status-notice", msg)
                                        .text_size(px(12.))
                                        .text_color(palette.text_primary),
                                ),
                        )
                    })
                    .when_some(self.form_error.clone(), |el, err| {
                        el.child(
                            live_alert("create-form-error", err)
                                .px(px(8.))
                                .py(px(6.))
                                .rounded(px(5.))
                                .border_1()
                                .border_color(palette.danger.alpha(0.4))
                                .bg(palette.danger.alpha(0.12))
                                .text_size(px(12.))
                                .text_color(palette.danger),
                        )
                    })
                    .children(
                        self.failed_more_drafts
                            .iter()
                            .enumerate()
                            .map(|(idx, draft)| {
                                let weak_restore = cx.weak_entity();
                                let weak_dismiss = cx.weak_entity();
                                let draft_name = if draft.snapshot.title.trim().is_empty() {
                                    "untitled draft".to_string()
                                } else {
                                    draft.snapshot.title.clone()
                                };
                                let title_label = if draft.snapshot.title.trim().is_empty() {
                                    "Unsaved draft (untitled)".to_string()
                                } else {
                                    format!("Unsaved draft: {}", draft.snapshot.title)
                                };
                                let reason = draft.error.clone();
                                h_flex()
                                    .id(format!("create-failed-draft-{idx}"))
                                    .px(px(8.))
                                    .py(px(6.))
                                    .gap(px(8.))
                                    .items_center()
                                    .justify_between()
                                    .rounded(px(5.))
                                    .border_1()
                                    .border_color(palette.danger.alpha(0.35))
                                    .bg(palette.surface)
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap(px(2.))
                                            .child(
                                                accessible_label_node(
                                                    format!("create-failed-draft-title-{idx}"),
                                                    title_label,
                                                )
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(palette.text_primary)
                                                .truncate(),
                                            )
                                            .child(
                                                accessible_label_node(
                                                    format!("create-failed-draft-reason-{idx}"),
                                                    reason,
                                                )
                                                .text_size(px(11.))
                                                .text_color(palette.text_muted)
                                                .truncate(),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_shrink_0()
                                            .gap(px(6.))
                                            .items_center()
                                            .child(
                                                accessible_button(
                                                    div()
                                                        .id(format!("create-restore-draft-{idx}"))
                                                        .debug_selector(move || {
                                                            format!("create-restore-draft-{idx}")
                                                        }),
                                                    format!("Restore {draft_name}"),
                                                    true,
                                                    &palette,
                                                    move |window, cx| {
                                                        let _ =
                                                            weak_restore.update(cx, |this, cx| {
                                                                this.restore_failed_draft(
                                                                    idx, window, cx,
                                                                );
                                                            });
                                                    },
                                                )
                                                .h(px(24.))
                                                .px(px(8.))
                                                .rounded(px(4.))
                                                .border_1()
                                                .border_color(palette.border)
                                                .bg(palette.surface_elevated)
                                                .flex()
                                                .items_center()
                                                .text_size(px(11.))
                                                .text_color(palette.text_primary)
                                                .hover(|s| s.bg(palette.surface_hover))
                                                .child("Restore"),
                                            )
                                            .child(
                                                accessible_button(
                                                    div()
                                                        .id(format!("create-dismiss-draft-{idx}"))
                                                        .debug_selector(move || {
                                                            format!("create-dismiss-draft-{idx}")
                                                        }),
                                                    format!("Dismiss {draft_name}"),
                                                    true,
                                                    &palette,
                                                    move |_, cx| {
                                                        let _ =
                                                            weak_dismiss.update(cx, |this, cx| {
                                                                this.dismiss_failed_draft(idx, cx);
                                                            });
                                                    },
                                                )
                                                .h(px(24.))
                                                .px(px(8.))
                                                .rounded(px(4.))
                                                .border_1()
                                                .border_color(palette.border)
                                                .bg(palette.surface_elevated)
                                                .flex()
                                                .items_center()
                                                .text_size(px(11.))
                                                .text_color(palette.text_secondary)
                                                .hover(|s| s.bg(palette.surface_hover))
                                                .child("Dismiss"),
                                            ),
                                    )
                            }),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(palette.border_subtle)
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap(px(7.))
                            .items_center()
                            .child(control_scope(
                                Switch::new("create-more-switch")
                                    .accessibility_label("Create more tasks")
                                    .checked(self.create_more)
                                    .on_change(move |checked, _, cx| {
                                        let val = *checked;
                                        let _ = weak_more.update(cx, |this, cx| {
                                            this.set_create_more(val, cx);
                                        });
                                    }),
                            ))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(palette.text_secondary)
                                    .child("Create more"),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .child(
                                accessible_button_with_focus(
                                    div().id("create-cancel-btn"),
                                    &self.cancel_btn_focus,
                                    "Cancel",
                                    true,
                                    &palette,
                                    move |window, cx| {
                                        let _ = weak_cancel.update(cx, |this, cx| {
                                            this.cancel(window, cx);
                                        });
                                    },
                                )
                                .aria_keyshortcuts("Escape")
                                .h(px(30.))
                                .px(px(10.))
                                .rounded(px(5.))
                                .border_1()
                                .border_color(palette.border)
                                .bg(palette.surface)
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_size(px(12.))
                                .text_color(palette.text_secondary)
                                .hover(|s| s.bg(palette.surface_hover))
                                .child("Cancel")
                                .child(kbd_hint("Esc", &palette)),
                            )
                            .child(
                                accessible_primary_button(
                                    div().id("create-submit-btn"),
                                    if self.is_submitting {
                                        "Creating…"
                                    } else {
                                        "Create Task"
                                    },
                                    !self.is_submitting,
                                    &palette,
                                    move |window, cx| {
                                        let _ = weak_submit.update(cx, |this, cx| {
                                            this.submit(window, cx);
                                        });
                                    },
                                )
                                .aria_keyshortcuts(if cfg!(target_os = "macos") {
                                    "Meta+Enter"
                                } else {
                                    "Control+Enter"
                                })
                                .h(px(30.))
                                .px(px(12.))
                                .rounded(px(5.))
                                .bg(if self.is_submitting {
                                    palette.surface_selected
                                } else {
                                    palette.accent
                                })
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .hover(|s| {
                                    if self.is_submitting {
                                        s
                                    } else {
                                        s.bg(palette.accent_hover)
                                    }
                                })
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if self.is_submitting {
                                            palette.text_muted
                                        } else {
                                            palette.accent_foreground
                                        })
                                        .child(if self.is_submitting {
                                            "Creating…"
                                        } else {
                                            "Create Task"
                                        }),
                                )
                                .child(kbd_hint("⌘↵", &palette)),
                            ),
                    ),
            )
    }
}
