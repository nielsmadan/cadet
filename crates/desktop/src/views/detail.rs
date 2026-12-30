use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;

use cadet_app::{TaskChanges, check_title, render_field_value};
use cadet_core::{
    Dependency, FieldDef, FieldType, FieldValue, Revision, Task, TaskUid, canonical_due_date,
    merge::TaskField,
};
use cadet_registry::BackendKind;
use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, FocusHandle, Focusable,
    FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window,
    div, prelude::FluentBuilder as _, px,
};
use gpui_component::input::{
    Input, InputEvent, InputState, MoveDown, MoveUp, Textarea, TextareaState,
};
use gpui_component::switch::Switch;
use gpui_component::text::TextView;
use gpui_component::tooltip::Tooltip;
use gpui_component::{Disableable as _, h_flex, v_flex};
use gpui_shortcutkit::GpuiShortcutRegistry;

use crate::service::{TaskDetailData, TaskRef, TaskRow, project_display_name};
use crate::theme::CadetPalette;
use crate::views::conflict::{
    ComparisonField, ConflictComparisonProps, FieldContent, OtherSource, OtherVersion,
    render_comparison, task_field_content, task_field_label,
};
use crate::views::glyphs::{
    StatusCategory, clickable, format_due_label, kbd_hint, priority_icon, priority_label,
    project_backend_pill, project_monogram, state_status_category, status_glyph, svg_icon,
};
use crate::views::triage::{CloseSlot, OwnedDialogSpec, TriageContext, open_owned_dialog};
use crate::window::CadetWindow;

#[derive(Debug, Clone)]
pub struct ExternalConflict {
    pub latest_detail: Option<TaskDetailData>,
}

#[derive(Debug, Clone, Default)]
pub struct PendingDetailSave {
    pub title: Option<String>,
    pub body: Option<String>,
    pub exit_body_edit: bool,
    pub input_texts: BTreeMap<String, String>,
    pub list_commits: BTreeMap<String, (Vec<String>, Option<String>, bool)>,
    pub bool_values: BTreeMap<String, Option<bool>>,
    pub enum_values: BTreeMap<String, Option<String>>,
}

impl PendingDetailSave {
    pub fn has_changes(&self) -> bool {
        self.title.is_some()
            || self.body.is_some()
            || !self.input_texts.is_empty()
            || !self.list_commits.is_empty()
            || !self.bool_values.is_empty()
            || !self.enum_values.is_empty()
    }

    fn covers_field(&self, name: &str) -> bool {
        self.input_texts.contains_key(name)
            || self.list_commits.contains_key(name)
            || self.bool_values.contains_key(name)
            || self.enum_values.contains_key(name)
    }

    pub fn merge(&mut self, next: Self) {
        if next.title.is_some() {
            self.title = next.title;
        }
        if next.body.is_some() {
            self.body = next.body;
        }
        self.exit_body_edit |= next.exit_body_edit;
        self.input_texts.extend(next.input_texts);
        for (name, (items, input_opt, cleared)) in next.list_commits {
            let merged_input = match self.list_commits.get(&name) {
                Some((_, prev_input, _)) => input_opt.or_else(|| prev_input.clone()),
                None => input_opt,
            };
            self.list_commits
                .insert(name, (items, merged_input, cleared));
        }
        self.bool_values.extend(next.bool_values);
        self.enum_values.extend(next.enum_values);
    }
}

pub enum CustomFieldEditor {
    Input {
        def: FieldDef,
        input: Entity<InputState>,
        dirty: bool,
        error: Option<String>,
    },
    Text {
        def: FieldDef,
        textarea: Entity<TextareaState>,
        dirty: bool,
        error: Option<String>,
    },
    Bool {
        def: FieldDef,
        value: Option<bool>,
        dirty: bool,
        error: Option<String>,
    },
    Enum {
        def: FieldDef,
        options: Vec<String>,
        value: Option<String>,
        dirty: bool,
        error: Option<String>,
    },
    List {
        def: FieldDef,
        items: Vec<String>,
        input: Entity<InputState>,
        items_dirty: bool,
        input_dirty: bool,
        cleared: bool,
        error: Option<String>,
    },
}

impl CustomFieldEditor {
    pub fn def(&self) -> &FieldDef {
        match self {
            CustomFieldEditor::Input { def, .. }
            | CustomFieldEditor::Text { def, .. }
            | CustomFieldEditor::Bool { def, .. }
            | CustomFieldEditor::Enum { def, .. }
            | CustomFieldEditor::List { def, .. } => def,
        }
    }

    pub fn is_dirty(&self) -> bool {
        match self {
            CustomFieldEditor::Input { dirty, .. }
            | CustomFieldEditor::Text { dirty, .. }
            | CustomFieldEditor::Bool { dirty, .. }
            | CustomFieldEditor::Enum { dirty, .. } => *dirty,
            CustomFieldEditor::List {
                items_dirty,
                input_dirty,
                cleared,
                ..
            } => *items_dirty || *input_dirty || *cleared,
        }
    }

    pub fn error(&self) -> Option<&str> {
        match self {
            CustomFieldEditor::Input { error, .. }
            | CustomFieldEditor::Text { error, .. }
            | CustomFieldEditor::Bool { error, .. }
            | CustomFieldEditor::Enum { error, .. }
            | CustomFieldEditor::List { error, .. } => error.as_deref(),
        }
    }

    fn set_error(&mut self, err: Option<String>) {
        match self {
            CustomFieldEditor::Input { error, .. }
            | CustomFieldEditor::Text { error, .. }
            | CustomFieldEditor::Bool { error, .. }
            | CustomFieldEditor::Enum { error, .. }
            | CustomFieldEditor::List { error, .. } => *error = err,
        }
    }

    fn is_sent_by(&self, name: &str, save: &PendingDetailSave, cx: &App) -> bool {
        match self {
            Self::Input { input, .. } => {
                save.input_texts.get(name).map(String::as_str) == Some(&*input.read(cx).value())
            }
            Self::Text { textarea, .. } => {
                save.input_texts.get(name).map(String::as_str) == Some(&*textarea.read(cx).value())
            }
            Self::Bool { value, .. } => save.bool_values.get(name) == Some(value),
            Self::Enum { value, .. } => save.enum_values.get(name) == Some(value),
            Self::List {
                items,
                input,
                cleared,
                ..
            } => {
                save.list_commits
                    .get(name)
                    .is_some_and(|(sent_items, sent_input, sent_cleared)| {
                        items == sent_items
                            && cleared == sent_cleared
                            && input.read(cx).value().trim()
                                == sent_input.as_deref().unwrap_or("").trim()
                    })
            }
        }
    }

    fn has_focused_input(&self, window: &Window, cx: &App) -> bool {
        match self {
            CustomFieldEditor::Input { input, .. } | CustomFieldEditor::List { input, .. } => {
                input.read(cx).focus_handle(cx).is_focused(window)
            }
            CustomFieldEditor::Text { textarea, .. } => {
                textarea.read(cx).focus_handle(cx).is_focused(window)
            }
            CustomFieldEditor::Bool { .. } | CustomFieldEditor::Enum { .. } => false,
        }
    }

    pub fn reset_from_value(
        &mut self,
        value: Option<&FieldValue>,
        window: &mut Window,
        cx: &mut App,
    ) {
        match self {
            CustomFieldEditor::Input {
                def,
                input,
                dirty,
                error,
            } => {
                let text = format_field_edit_value(def, value);
                input.update(cx, |state, cx| state.set_value(text, window, cx));
                *dirty = false;
                *error = None;
            }
            CustomFieldEditor::Text {
                def,
                textarea,
                dirty,
                error,
            } => {
                let text = format_field_edit_value(def, value);
                textarea.update(cx, |state, cx| state.set_value(text, window, cx));
                *dirty = false;
                *error = None;
            }
            CustomFieldEditor::Bool {
                value: cur,
                dirty,
                error,
                ..
            } => {
                *cur = match value {
                    Some(FieldValue::Bool(b)) => Some(*b),
                    _ => None,
                };
                *dirty = false;
                *error = None;
            }
            CustomFieldEditor::Enum {
                value: cur,
                dirty,
                error,
                ..
            } => {
                *cur = match value {
                    Some(FieldValue::Str(s)) => Some(s.clone()),
                    _ => None,
                };
                *dirty = false;
                *error = None;
            }
            CustomFieldEditor::List {
                items,
                input,
                items_dirty,
                input_dirty,
                cleared,
                error,
                ..
            } => {
                *items = match value {
                    Some(FieldValue::List(list)) => list.clone(),
                    _ => Vec::new(),
                };
                input.update(cx, |state, cx| state.set_value("", window, cx));
                *items_dirty = false;
                *input_dirty = false;
                *cleared = false;
                *error = None;
            }
        }
    }

    pub fn mark_cleared(&mut self, on_disk: bool, window: &mut Window, cx: &mut App) {
        match self {
            CustomFieldEditor::Input {
                input,
                dirty,
                error,
                ..
            } => {
                input.update(cx, |state, cx| state.set_value("", window, cx));
                *dirty = on_disk;
                *error = None;
            }
            CustomFieldEditor::Text {
                textarea,
                dirty,
                error,
                ..
            } => {
                textarea.update(cx, |state, cx| state.set_value("", window, cx));
                *dirty = on_disk;
                *error = None;
            }
            CustomFieldEditor::Bool {
                value,
                dirty,
                error,
                ..
            } => {
                *value = None;
                *dirty = on_disk;
                *error = None;
            }
            CustomFieldEditor::Enum {
                value,
                dirty,
                error,
                ..
            } => {
                *value = None;
                *dirty = on_disk;
                *error = None;
            }
            CustomFieldEditor::List {
                items,
                input,
                items_dirty,
                input_dirty,
                cleared,
                error,
                ..
            } => {
                items.clear();
                input.update(cx, |state, cx| state.set_value("", window, cx));
                *items_dirty = false;
                *input_dirty = false;
                *cleared = on_disk;
                *error = None;
            }
        }
    }

    pub fn snapshot(&self, cx: &App) -> CustomFieldSnapshot {
        match self {
            CustomFieldEditor::Input { input, .. } => {
                CustomFieldSnapshot::Input(input.read(cx).value().to_string())
            }
            CustomFieldEditor::Text { textarea, .. } => {
                CustomFieldSnapshot::Text(textarea.read(cx).value().to_string())
            }
            CustomFieldEditor::Bool { value, .. } => CustomFieldSnapshot::Bool(*value),
            CustomFieldEditor::Enum { value, .. } => CustomFieldSnapshot::Enum(value.clone()),
            CustomFieldEditor::List {
                items,
                input,
                cleared,
                ..
            } => CustomFieldSnapshot::List {
                items: items.clone(),
                input: input.read(cx).value().to_string(),
                cleared: *cleared,
            },
        }
    }

    pub fn current_content(&self, cx: &App) -> FieldContent {
        match self {
            CustomFieldEditor::Input { input, .. } => {
                FieldContent::from_text(input.read(cx).value().to_string())
            }
            CustomFieldEditor::Text { textarea, .. } => {
                FieldContent::from_text(textarea.read(cx).value().to_string())
            }
            CustomFieldEditor::Bool { value, .. } => value
                .map(|b| b.to_string())
                .map_or(FieldContent::Empty, FieldContent::from_text),
            CustomFieldEditor::Enum { value, .. } => value
                .clone()
                .map_or(FieldContent::Empty, FieldContent::from_text),
            CustomFieldEditor::List {
                items,
                input,
                cleared,
                ..
            } => {
                let raw = input.read(cx).value().to_string();
                if *cleared && items.is_empty() && raw.trim().is_empty() {
                    FieldContent::Empty
                } else {
                    FieldContent::from_text(merge_list_items(items, &raw).join(", "))
                }
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum CustomFieldSnapshot {
    Input(String),
    Text(String),
    Bool(Option<bool>),
    Enum(Option<String>),
    List {
        items: Vec<String>,
        input: String,
        cleared: bool,
    },
}

#[derive(Clone)]
pub struct DetailInputSnapshot {
    pub title: String,
    pub body: String,
    pub custom_fields: BTreeMap<String, CustomFieldSnapshot>,
}

#[derive(Debug, Clone)]
pub struct PendingKeepMine {
    pub min_gen: u64,
    pub shown_revision: Option<Revision>,
}

pub struct DetailEditorState {
    pub show_finished: bool,
    pub detail: TaskDetailData,
    pub base_revision: Revision,
    pub title_input: Entity<InputState>,
    pub title_dirty: bool,
    pub title_error: Option<String>,
    pub body_textarea: Entity<TextareaState>,
    pub body_dirty: bool,
    pub body_editing: bool,
    pub custom_fields: BTreeMap<String, CustomFieldEditor>,
    pub conflict: Option<ExternalConflict>,
    pub conflict_load_error: Option<String>,
    pub conflict_load_gone: bool,
    pub pending_keep_mine: Option<PendingKeepMine>,
    pub _core_subscriptions: Vec<Subscription>,
    pub _field_subscriptions: Vec<Subscription>,
}

fn build_custom_field_editors(
    defs: &[FieldDef],
    values: &BTreeMap<String, FieldValue>,
    window: &mut Window,
    cx: &mut Context<CadetWindow>,
) -> (BTreeMap<String, CustomFieldEditor>, Vec<Subscription>) {
    let mut custom_fields = BTreeMap::new();
    let mut subscriptions = Vec::new();
    for def in defs {
        let existing = values.get(&def.name);
        let field_name = def.name.clone();
        let editor = match &def.ty {
            FieldType::Str
            | FieldType::Int
            | FieldType::Float
            | FieldType::Date
            | FieldType::DateTime => {
                let initial = format_field_edit_value(def, existing);
                let placeholder = field_placeholder(&def.ty);
                let input = cx.new(|cx| {
                    let mut state = InputState::new(window, cx).placeholder(placeholder);
                    state.set_value(initial, window, cx);
                    state
                });
                let name_for_sub = field_name.clone();
                subscriptions.push(cx.subscribe_in(
                    &input,
                    window,
                    move |this, state, event: &InputEvent, window, cx| match event {
                        InputEvent::Focus => {
                            let window_id = window.window_handle().window_id();
                            this.shortcuts().interrupt_pending_chords(window_id, cx);
                        }
                        InputEvent::Change => {
                            let raw = state.read(cx).value().to_string();
                            if let Some(editor) = this.detail_editor_mut() {
                                let existing = editor.detail.task.fields.get(&name_for_sub);
                                if let Some(CustomFieldEditor::Input {
                                    def, dirty, error, ..
                                }) = editor.custom_fields.get_mut(&name_for_sub)
                                {
                                    let base = format_field_edit_value(def, existing);
                                    *dirty = raw != base;
                                    *error = if *dirty {
                                        parse_field_input(def, &raw).err()
                                    } else {
                                        None
                                    };
                                }
                            }
                            cx.notify();
                        }
                        InputEvent::PressEnter { .. } => {
                            this.commit_detail_custom_field(&name_for_sub, window, cx);
                        }
                        InputEvent::Blur => {}
                    },
                ));
                CustomFieldEditor::Input {
                    def: def.clone(),
                    input,
                    dirty: false,
                    error: None,
                }
            }
            FieldType::Text => {
                let initial = format_field_edit_value(def, existing);
                let textarea = cx.new(|cx| {
                    let mut state = TextareaState::new(window, cx).placeholder("Enter text…");
                    state.set_value(initial, window, cx);
                    state
                });
                let name_for_sub = field_name.clone();
                subscriptions.push(cx.subscribe_in(
                    &textarea,
                    window,
                    move |this, state, event: &InputEvent, window, cx| match event {
                        InputEvent::Focus => {
                            let window_id = window.window_handle().window_id();
                            this.shortcuts().interrupt_pending_chords(window_id, cx);
                        }
                        InputEvent::Change => {
                            let raw = state.read(cx).value().to_string();
                            if let Some(editor) = this.detail_editor_mut() {
                                let existing = editor.detail.task.fields.get(&name_for_sub);
                                if let Some(CustomFieldEditor::Text {
                                    def, dirty, error, ..
                                }) = editor.custom_fields.get_mut(&name_for_sub)
                                {
                                    let base = format_field_edit_value(def, existing);
                                    *dirty = raw != base;
                                    *error = if *dirty {
                                        parse_field_input(def, &raw).err()
                                    } else {
                                        None
                                    };
                                }
                            }
                            cx.notify();
                        }
                        InputEvent::PressEnter {
                            secondary: true, ..
                        } => {
                            this.commit_detail_custom_field(&name_for_sub, window, cx);
                        }
                        InputEvent::PressEnter { .. } | InputEvent::Blur => {}
                    },
                ));
                CustomFieldEditor::Text {
                    def: def.clone(),
                    textarea,
                    dirty: false,
                    error: None,
                }
            }
            FieldType::Bool => CustomFieldEditor::Bool {
                def: def.clone(),
                value: match existing {
                    Some(FieldValue::Bool(b)) => Some(*b),
                    _ => None,
                },
                dirty: false,
                error: None,
            },
            FieldType::Enum(options) => CustomFieldEditor::Enum {
                def: def.clone(),
                options: options.clone(),
                value: match existing {
                    Some(FieldValue::Str(s)) => Some(s.clone()),
                    _ => None,
                },
                dirty: false,
                error: None,
            },
            FieldType::ListStr => {
                let items = match existing {
                    Some(FieldValue::List(list)) => list.clone(),
                    _ => Vec::new(),
                };
                let input = cx.new(|cx| {
                    InputState::new(window, cx).placeholder("Add item(s), comma-separated")
                });
                let name_for_sub = field_name.clone();
                subscriptions.push(cx.subscribe_in(
                    &input,
                    window,
                    move |this, state, event: &InputEvent, window, cx| match event {
                        InputEvent::Focus => {
                            let window_id = window.window_handle().window_id();
                            this.shortcuts().interrupt_pending_chords(window_id, cx);
                        }
                        InputEvent::Change => {
                            let raw = state.read(cx).value().to_string();
                            if let Some(editor) = this.detail_editor_mut()
                                && let Some(CustomFieldEditor::List {
                                    input_dirty, error, ..
                                }) = editor.custom_fields.get_mut(&name_for_sub)
                            {
                                *input_dirty = !raw.trim().is_empty();
                                *error = None;
                            }
                            cx.notify();
                        }
                        InputEvent::PressEnter { .. } => {
                            this.commit_detail_list_field_input(&name_for_sub, window, cx);
                        }
                        InputEvent::Blur => {}
                    },
                ));
                CustomFieldEditor::List {
                    def: def.clone(),
                    items,
                    input,
                    items_dirty: false,
                    input_dirty: false,
                    cleared: false,
                    error: None,
                }
            }
        };
        custom_fields.insert(field_name, editor);
    }
    (custom_fields, subscriptions)
}

impl DetailEditorState {
    pub fn new(detail: TaskDetailData, window: &mut Window, cx: &mut Context<CadetWindow>) -> Self {
        let base_revision = detail.revision.clone();
        let initial_title = detail.task.title.clone();
        let initial_body = detail.task.body.clone();

        let title_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("Task title");
            state.set_value(initial_title, window, cx);
            state
        });
        let body_textarea = cx.new(|cx| {
            let mut state =
                TextareaState::new(window, cx).placeholder("Write Markdown description…");
            state.set_value(initial_body, window, cx);
            state
        });

        let mut core_subscriptions = Vec::new();
        core_subscriptions.push(cx.subscribe_in(
            &title_input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Focus => {
                    let window_id = window.window_handle().window_id();
                    this.shortcuts().interrupt_pending_chords(window_id, cx);
                }
                InputEvent::Change => {
                    let val = state.read(cx).value().to_string();
                    if let Some(editor) = this.detail_editor_mut() {
                        editor.title_dirty = val != editor.detail.task.title;
                        editor.title_error = if editor.title_dirty {
                            check_title(&val).err()
                        } else {
                            None
                        };
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.commit_detail_title(window, cx);
                }
                InputEvent::Blur => {}
            },
        ));
        core_subscriptions.push(cx.subscribe_in(
            &body_textarea,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Focus => {
                    let window_id = window.window_handle().window_id();
                    this.shortcuts().interrupt_pending_chords(window_id, cx);
                }
                InputEvent::Change => {
                    let val = state.read(cx).value().to_string();
                    if let Some(editor) = this.detail_editor_mut() {
                        editor.body_dirty = val != editor.detail.task.body;
                    }
                    cx.notify();
                }
                InputEvent::PressEnter {
                    secondary: true, ..
                } => {
                    this.commit_detail_body(true, window, cx);
                }
                InputEvent::PressEnter { .. } | InputEvent::Blur => {}
            },
        ));

        let (custom_fields, field_subscriptions) =
            build_custom_field_editors(&detail.config.fields, &detail.task.fields, window, cx);

        Self {
            show_finished: false,
            detail,
            base_revision,
            title_input,
            title_dirty: false,
            title_error: None,
            body_textarea,
            body_dirty: false,
            body_editing: false,
            custom_fields,
            conflict: None,
            conflict_load_error: None,
            conflict_load_gone: false,
            pending_keep_mine: None,
            _core_subscriptions: core_subscriptions,
            _field_subscriptions: field_subscriptions,
        }
    }

    pub fn matches(&self, project_id: &str, uid: &str) -> bool {
        self.detail.project.id == project_id && self.detail.task.uid.as_str() == uid
    }

    pub fn is_dirty(&self) -> bool {
        self.title_dirty
            || self.body_dirty
            || self.custom_fields.values().any(CustomFieldEditor::is_dirty)
    }

    // Edits that none of the saves on their way carry as they are now.
    pub fn has_unsent_edits(&self, sent: &[&PendingDetailSave], cx: &App) -> bool {
        let last_title = sent.iter().rev().find_map(|save| save.title.as_deref());
        let last_body = sent.iter().rev().find_map(|save| save.body.as_deref());
        self.is_title_unsent(last_title, cx)
            || self.is_body_unsent(last_body, cx)
            || self.custom_fields.iter().any(|(name, editor)| {
                let last = sent.iter().rev().find(|save| save.covers_field(name));
                editor.is_dirty() && !last.is_some_and(|save| editor.is_sent_by(name, save, cx))
            })
    }

    pub fn has_focused_input(&self, window: &Window, cx: &App) -> bool {
        self.title_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
            || self
                .body_textarea
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .custom_fields
                .values()
                .any(|editor| editor.has_focused_input(window, cx))
    }

    pub fn body_editing(&self) -> bool {
        self.body_editing
    }

    pub fn enter_body_edit(
        &mut self,
        window: &mut Window,
        cx: &mut App,
        registry: &Entity<GpuiShortcutRegistry>,
    ) {
        self.body_editing = true;
        let window_id = window.window_handle().window_id();
        registry.update(cx, |reg, _| reg.interrupt(window_id));
        self.body_textarea
            .update(cx, |state, cx| state.focus(window, cx));
    }

    pub fn exit_body_edit(&mut self) {
        self.body_editing = false;
    }

    pub fn discard_title(&mut self, window: &mut Window, cx: &mut App) {
        let title = self.detail.task.title.clone();
        self.title_input
            .update(cx, |state, cx| state.set_value(title, window, cx));
        self.title_dirty = false;
        self.title_error = None;
    }

    pub fn discard_body(&mut self, window: &mut Window, cx: &mut App) {
        let body = self.detail.task.body.clone();
        self.body_textarea
            .update(cx, |state, cx| state.set_value(body, window, cx));
        self.body_dirty = false;
        self.body_editing = false;
    }

    pub fn capture_input_snapshot(&self, cx: &App) -> DetailInputSnapshot {
        DetailInputSnapshot {
            title: self.title_input.read(cx).value().to_string(),
            body: self.body_textarea.read(cx).value().to_string(),
            custom_fields: self
                .custom_fields
                .iter()
                .map(|(name, editor)| (name.clone(), editor.snapshot(cx)))
                .collect(),
        }
    }

    pub fn apply_reload(
        &mut self,
        detail: TaskDetailData,
        window: &mut Window,
        cx: &mut Context<CadetWindow>,
    ) {
        let schema_changed = detail.config.fields != self.detail.config.fields;
        self.base_revision = detail.revision.clone();
        self.detail = detail;
        self.conflict = None;
        self.conflict_load_error = None;
        self.conflict_load_gone = false;
        self.pending_keep_mine = None;
        self.discard_title(window, cx);
        let body = self.detail.task.body.clone();
        self.body_textarea
            .update(cx, |state, cx| state.set_value(body, window, cx));
        self.body_dirty = false;
        if schema_changed {
            let (fields, subs) = build_custom_field_editors(
                &self.detail.config.fields,
                &self.detail.task.fields,
                window,
                cx,
            );
            self.custom_fields = fields;
            self._field_subscriptions = subs;
        } else {
            for (name, editor) in &mut self.custom_fields {
                editor.reset_from_value(self.detail.task.fields.get(name), window, cx);
            }
        }
    }

    pub fn apply_reload_from_snapshot(
        &mut self,
        detail: TaskDetailData,
        snapshot: Option<&DetailInputSnapshot>,
        window: &mut Window,
        cx: &mut Context<CadetWindow>,
    ) {
        let Some(snap) = snapshot else {
            self.apply_reload(detail, window, cx);
            return;
        };
        let cur_title = self.title_input.read(cx).value().to_string();
        let title_edited_after_click = cur_title != snap.title;
        let cur_body = self.body_textarea.read(cx).value().to_string();
        let body_edited_after_click = cur_body != snap.body;
        let post_click_fields: std::collections::HashSet<String> = self
            .custom_fields
            .iter()
            .filter(|(name, editor)| snap.custom_fields.get(*name) != Some(&editor.snapshot(cx)))
            .map(|(name, _)| name.clone())
            .collect();
        if !title_edited_after_click && !body_edited_after_click && post_click_fields.is_empty() {
            self.apply_reload(detail, window, cx);
            return;
        }
        let prev_task = self.detail.task.clone();
        let prev_defs = self.detail.config.fields.clone();
        let schema_changed = detail.config.fields != prev_defs;
        let title_still_dirty = title_edited_after_click && cur_title != detail.task.title;
        let body_still_dirty = body_edited_after_click && cur_body != detail.task.body;
        let field_overtaken = post_click_fields.iter().any(|name| {
            detail.task.fields.get(name) != prev_task.fields.get(name)
                || prev_defs.iter().find(|d| d.name == *name)
                    != detail.config.fields.iter().find(|d| d.name == *name)
        });
        let dirty_overtaken = (title_still_dirty && detail.task.title != prev_task.title)
            || (body_still_dirty && detail.task.body != prev_task.body)
            || field_overtaken;
        self.detail = detail;
        self.pending_keep_mine = None;
        self.conflict_load_error = None;
        self.conflict_load_gone = false;
        if dirty_overtaken {
            self.conflict = Some(ExternalConflict {
                latest_detail: Some(self.detail.clone()),
            });
        } else {
            self.base_revision = self.detail.revision.clone();
            self.conflict = None;
        }
        if !title_edited_after_click {
            self.discard_title(window, cx);
        } else {
            self.title_dirty = cur_title != self.detail.task.title;
            self.title_error = if self.title_dirty {
                check_title(&cur_title).err()
            } else {
                None
            };
        }
        if !body_edited_after_click {
            let body = self.detail.task.body.clone();
            self.body_textarea
                .update(cx, |state, cx| state.set_value(body, window, cx));
            self.body_dirty = false;
        } else {
            self.body_dirty = cur_body != self.detail.task.body;
        }
        if schema_changed {
            let prev_post_click: BTreeMap<String, CustomFieldEditor> = post_click_fields
                .iter()
                .filter_map(|name| self.custom_fields.remove_entry(name))
                .collect();
            let (mut fields, subs) = build_custom_field_editors(
                &self.detail.config.fields,
                &self.detail.task.fields,
                window,
                cx,
            );
            let kept_any = !prev_post_click.is_empty();
            for (name, editor) in prev_post_click {
                fields.insert(name, editor);
            }
            self.custom_fields = fields;
            if kept_any {
                self._field_subscriptions.extend(subs);
            } else {
                self._field_subscriptions = subs;
            }
        } else {
            for (name, editor) in &mut self.custom_fields {
                if !post_click_fields.contains(name) {
                    editor.reset_from_value(self.detail.task.fields.get(name), window, cx);
                }
            }
        }
    }

    pub fn apply_background_detail(
        &mut self,
        detail: TaskDetailData,
        window: &mut Window,
        cx: &mut Context<CadetWindow>,
    ) {
        if !self.is_dirty() {
            let is_same = detail.revision == self.base_revision
                && detail.config.fields == self.detail.config.fields;
            if is_same {
                // Leaves the inputs alone, with the cursor and selection the user has in them.
                self.detail = detail;
                self.conflict = None;
                self.conflict_load_error = None;
                self.conflict_load_gone = false;
                self.pending_keep_mine = None;
                return;
            }
            let was_editing = self.body_editing;
            self.apply_reload(detail, window, cx);
            self.body_editing = was_editing;
            return;
        }
        self.detail.can_undo = detail.can_undo;
        self.detail.file_path = detail.file_path.clone();
        self.detail.config.name.clone_from(&detail.config.name);
        self.detail.config.prefix.clone_from(&detail.config.prefix);
        self.detail.task.key.clone_from(&detail.task.key);
        self.detail.dependencies.clone_from(&detail.dependencies);
        if detail.revision == self.base_revision {
            self.detail.hierarchy.clone_from(&detail.hierarchy);
            self.detail.parent_support = detail.parent_support;
        }
        if detail.revision != self.base_revision {
            self.conflict = Some(ExternalConflict {
                latest_detail: Some(detail),
            });
            self.conflict_load_error = None;
            self.conflict_load_gone = false;
        } else if let Some(conflict) = self.conflict.as_mut() {
            conflict.latest_detail = Some(detail);
            self.conflict_load_error = None;
            self.conflict_load_gone = false;
        }
    }

    // `written` is the task as Cadet saved it, `detail` how it was read back afterwards.
    pub fn apply_saved_detail(
        &mut self,
        detail: TaskDetailData,
        written: &Task,
        saved: &PendingDetailSave,
        window: &mut Window,
        cx: &mut App,
    ) {
        // The old revision stays, so that saving over the other change is refused until the
        // user has chosen.
        let is_overtaken = self.is_overtaken_by(&detail.task, written, saved, cx);
        self.conflict = is_overtaken.then(|| ExternalConflict {
            latest_detail: Some(detail.clone()),
        });
        self.conflict_load_error = None;
        self.conflict_load_gone = false;
        if !is_overtaken {
            self.base_revision = detail.revision.clone();
        }
        let before = std::mem::replace(&mut self.detail, detail).task;
        self.pending_keep_mine = None;
        self.refresh_untouched(&before, saved, window, cx);
        if let Some(ref sent_title) = saved.title {
            let cur = self.title_input.read(cx).value().to_string();
            if cur == *sent_title {
                if cur != self.detail.task.title {
                    let title = self.detail.task.title.clone();
                    self.title_input
                        .update(cx, |state, cx| state.set_value(title, window, cx));
                }
                self.title_dirty = false;
                self.title_error = None;
            } else {
                self.title_dirty = cur != self.detail.task.title;
                self.title_error = if self.title_dirty {
                    check_title(&cur).err()
                } else {
                    None
                };
            }
        }
        if let Some(ref sent_body) = saved.body {
            let cur = self.body_textarea.read(cx).value().to_string();
            if cur == *sent_body {
                if cur != self.detail.task.body {
                    let body = self.detail.task.body.clone();
                    self.body_textarea
                        .update(cx, |state, cx| state.set_value(body, window, cx));
                }
                self.body_dirty = false;
                if saved.exit_body_edit {
                    self.body_editing = false;
                }
            } else {
                self.body_dirty = cur != self.detail.task.body;
            }
        }
        for (field_name, sent_raw) in &saved.input_texts {
            let disk_val = self.detail.task.fields.get(field_name);
            match self.custom_fields.get_mut(field_name) {
                Some(CustomFieldEditor::Input {
                    def,
                    input,
                    dirty,
                    error,
                }) => {
                    let cur = input.read(cx).value().to_string();
                    if cur == *sent_raw {
                        let text = format_field_edit_value(def, disk_val);
                        input.update(cx, |state, cx| state.set_value(text, window, cx));
                        *dirty = false;
                        *error = None;
                    } else {
                        let base = format_field_edit_value(def, disk_val);
                        *dirty = cur != base;
                        *error = if *dirty {
                            parse_field_input(def, &cur).err()
                        } else {
                            None
                        };
                    }
                }
                Some(CustomFieldEditor::Text {
                    def,
                    textarea,
                    dirty,
                    error,
                }) => {
                    let cur = textarea.read(cx).value().to_string();
                    if cur == *sent_raw {
                        let text = format_field_edit_value(def, disk_val);
                        textarea.update(cx, |state, cx| state.set_value(text, window, cx));
                        *dirty = false;
                        *error = None;
                    } else {
                        let base = format_field_edit_value(def, disk_val);
                        *dirty = cur != base;
                        *error = if *dirty {
                            parse_field_input(def, &cur).err()
                        } else {
                            None
                        };
                    }
                }
                _ => {}
            }
        }
        for (field_name, sent_bool) in &saved.bool_values {
            let disk_val = self.detail.task.fields.get(field_name);
            if let Some(CustomFieldEditor::Bool {
                value,
                dirty,
                error,
                ..
            }) = self.custom_fields.get_mut(field_name)
            {
                let disk_bool = match disk_val {
                    Some(FieldValue::Bool(b)) => Some(*b),
                    _ => None,
                };
                if value == sent_bool {
                    *value = disk_bool;
                    *dirty = false;
                    *error = None;
                } else {
                    *dirty = *value != disk_bool;
                    *error = None;
                }
            }
        }
        for (field_name, sent_enum) in &saved.enum_values {
            let disk_val = self.detail.task.fields.get(field_name);
            if let Some(CustomFieldEditor::Enum {
                value,
                dirty,
                error,
                ..
            }) = self.custom_fields.get_mut(field_name)
            {
                let disk_enum = match disk_val {
                    Some(FieldValue::Str(s)) => Some(s.clone()),
                    _ => None,
                };
                if value == sent_enum {
                    *value = disk_enum;
                    *dirty = false;
                    *error = None;
                } else {
                    *dirty = *value != disk_enum;
                    *error = None;
                }
            }
        }
        for (field_name, (sent_items, sent_input, sent_cleared)) in &saved.list_commits {
            let disk_val = self.detail.task.fields.get(field_name);
            if let Some(CustomFieldEditor::List {
                items,
                input,
                items_dirty,
                input_dirty,
                cleared,
                error,
                ..
            }) = self.custom_fields.get_mut(field_name)
            {
                let disk_items = match disk_val {
                    Some(FieldValue::List(list)) => list.clone(),
                    _ => Vec::new(),
                };
                if items == sent_items && cleared == sent_cleared {
                    *items = disk_items;
                    *items_dirty = false;
                    *cleared = false;
                } else {
                    *items_dirty = *items != disk_items || (*cleared && !disk_items.is_empty());
                }
                if let Some(sent_in) = sent_input {
                    let cur_in = input.read(cx).value().to_string();
                    if cur_in == *sent_in {
                        input.update(cx, |state, cx| state.set_value("", window, cx));
                        *input_dirty = false;
                    } else {
                        *input_dirty = !cur_in.trim().is_empty();
                    }
                }
                *error = None;
            }
        }
    }

    // Whether somebody else changed what the user has typed over: the value Cadet has just
    // written where the input was saved, and the one the editor showed where it was not.
    fn is_overtaken_by(
        &self,
        latest: &Task,
        written: &Task,
        saved: &PendingDetailSave,
        cx: &App,
    ) -> bool {
        let shown = &self.detail.task;
        let title_base = saved.title.as_ref().map_or(shown, |_| written);
        let body_base = saved.body.as_ref().map_or(shown, |_| written);
        self.is_title_unsent(saved.title.as_deref(), cx)
            && latest.title.trim() != title_base.title.trim()
            || self.is_body_unsent(saved.body.as_deref(), cx) && latest.body != body_base.body
            || self.custom_fields.iter().any(|(name, editor)| {
                let is_saved = saved.covers_field(name);
                let base = if is_saved { written } else { shown };
                editor.is_dirty()
                    && !(is_saved && editor.is_sent_by(name, saved, cx))
                    && latest.fields.get(name) != base.fields.get(name)
            })
    }

    fn is_title_unsent(&self, sent: Option<&str>, cx: &App) -> bool {
        self.title_dirty
            && sent.unwrap_or(&self.detail.task.title) != &*self.title_input.read(cx).value()
    }

    fn is_body_unsent(&self, sent: Option<&str>, cx: &App) -> bool {
        self.body_dirty
            && sent.unwrap_or(&self.detail.task.body) != &*self.body_textarea.read(cx).value()
    }

    // Shows what others have changed in the inputs the user has not typed in.
    fn refresh_untouched(
        &mut self,
        before: &Task,
        saved: &PendingDetailSave,
        window: &mut Window,
        cx: &mut App,
    ) {
        let task = &self.detail.task;
        if !self.title_dirty && saved.title.is_none() && task.title != before.title {
            let title = task.title.clone();
            self.title_input
                .update(cx, |state, cx| state.set_value(title, window, cx));
        }
        if !self.body_dirty && saved.body.is_none() && task.body != before.body {
            let body = task.body.clone();
            self.body_textarea
                .update(cx, |state, cx| state.set_value(body, window, cx));
        }
        for (name, editor) in &mut self.custom_fields {
            let latest = task.fields.get(name);
            if !editor.is_dirty() && !saved.covers_field(name) && latest != before.fields.get(name)
            {
                editor.reset_from_value(latest, window, cx);
            }
        }
    }

    pub fn rollback_failed_save(
        &mut self,
        failed: &PendingDetailSave,
        err: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        for (field_name, sent_raw) in &failed.input_texts {
            let disk_val = self.detail.task.fields.get(field_name);
            if let Some(editor) = self.custom_fields.get_mut(field_name) {
                let should_reset = sent_raw.is_empty()
                    && match editor {
                        CustomFieldEditor::Input { input, .. } => input.read(cx).value().is_empty(),
                        CustomFieldEditor::Text { textarea, .. } => {
                            textarea.read(cx).value().is_empty()
                        }
                        _ => false,
                    };
                if should_reset {
                    editor.reset_from_value(disk_val, window, cx);
                }
                editor.set_error(Some(err.to_string()));
            }
        }
        for (field_name, sent_bool) in &failed.bool_values {
            let disk_val = self.detail.task.fields.get(field_name);
            if let Some(editor) = self.custom_fields.get_mut(field_name)
                && matches!(editor, CustomFieldEditor::Bool { value, .. } if value == sent_bool)
            {
                editor.reset_from_value(disk_val, window, cx);
                editor.set_error(Some(err.to_string()));
            }
        }
        for (field_name, sent_enum) in &failed.enum_values {
            let disk_val = self.detail.task.fields.get(field_name);
            if let Some(editor) = self.custom_fields.get_mut(field_name)
                && matches!(editor, CustomFieldEditor::Enum { value, .. } if value == sent_enum)
            {
                editor.reset_from_value(disk_val, window, cx);
                editor.set_error(Some(err.to_string()));
            }
        }
        for (field_name, (_, _, sent_cleared)) in &failed.list_commits {
            let stored = match self.detail.task.fields.get(field_name) {
                Some(FieldValue::List(list)) => list.clone(),
                _ => Vec::new(),
            };
            if let Some(CustomFieldEditor::List {
                items,
                input,
                items_dirty,
                input_dirty,
                cleared,
                error,
                ..
            }) = self.custom_fields.get_mut(field_name)
            {
                if *sent_cleared && *cleared {
                    items.clone_from(&stored);
                    *cleared = false;
                }
                *items_dirty = *items != stored;
                *input_dirty = !input.read(cx).value().trim().is_empty();
                *error = Some(err.to_string());
            }
        }
    }

    pub fn apply_external_mutation_detail(
        &mut self,
        detail: TaskDetailData,
        expected_base: Option<&Revision>,
        window: &mut Window,
        cx: &mut Context<CadetWindow>,
    ) {
        if !self.is_dirty() {
            let was_editing = self.body_editing;
            self.apply_reload(detail, window, cx);
            self.body_editing = was_editing;
            return;
        }
        let base_matches = expected_base.is_some_and(|rev| rev == &self.base_revision);
        if self.conflict.is_none() && base_matches {
            let shown = self.detail.task.clone();
            self.apply_saved_detail(detail, &shown, &PendingDetailSave::default(), window, cx);
        } else {
            self.conflict = Some(ExternalConflict {
                latest_detail: Some(detail),
            });
            self.conflict_load_error = None;
            self.conflict_load_gone = false;
        }
    }

    pub fn collect_dirty_changes(
        &mut self,
        cx: &App,
    ) -> Result<(TaskChanges, PendingDetailSave), String> {
        let mut changes = TaskChanges::default();
        let mut pending = PendingDetailSave::default();

        if self.title_dirty {
            let raw = self.title_input.read(cx).value().to_string();
            if let Err(err) = check_title(&raw) {
                self.title_error = Some(err.clone());
                return Err(err);
            }
            self.title_error = None;
            changes.title = Some(raw.clone());
            pending.title = Some(raw);
        }

        if self.body_dirty {
            let raw = self.body_textarea.read(cx).value().to_string();
            changes.body = Some(raw.clone());
            pending.body = Some(raw);
            pending.exit_body_edit = true;
        }

        let field_names: Vec<String> = self
            .custom_fields
            .iter()
            .filter(|(_, editor)| editor.is_dirty())
            .map(|(name, _)| name.clone())
            .collect();

        for name in field_names {
            match self.custom_fields.get(&name) {
                Some(CustomFieldEditor::Input { def, input, .. }) => {
                    let raw = input.read(cx).value().to_string();
                    match parse_field_input(def, &raw) {
                        Ok(value) => {
                            if let Some(editor) = self.custom_fields.get_mut(&name) {
                                editor.set_error(None);
                            }
                            changes.fields.insert(name.clone(), value);
                            pending.input_texts.insert(name, raw);
                        }
                        Err(err) => {
                            if let Some(editor) = self.custom_fields.get_mut(&name) {
                                editor.set_error(Some(err.clone()));
                            }
                            return Err(format!("{name}: {err}"));
                        }
                    }
                }
                Some(CustomFieldEditor::Text { def, textarea, .. }) => {
                    let raw = textarea.read(cx).value().to_string();
                    match parse_field_input(def, &raw) {
                        Ok(value) => {
                            if let Some(editor) = self.custom_fields.get_mut(&name) {
                                editor.set_error(None);
                            }
                            changes.fields.insert(name.clone(), value);
                            pending.input_texts.insert(name, raw);
                        }
                        Err(err) => {
                            if let Some(editor) = self.custom_fields.get_mut(&name) {
                                editor.set_error(Some(err.clone()));
                            }
                            return Err(format!("{name}: {err}"));
                        }
                    }
                }
                Some(CustomFieldEditor::Bool { def, value, .. }) => {
                    let parsed = match value {
                        Some(b) => Ok(Some(FieldValue::Bool(*b))),
                        None if def.required => Err("Required field.".to_string()),
                        None => Ok(None),
                    };
                    match parsed {
                        Ok(val) => {
                            let sent = *value;
                            if let Some(editor) = self.custom_fields.get_mut(&name) {
                                editor.set_error(None);
                            }
                            changes.fields.insert(name.clone(), val);
                            pending.bool_values.insert(name, sent);
                        }
                        Err(err) => {
                            if let Some(editor) = self.custom_fields.get_mut(&name) {
                                editor.set_error(Some(err.clone()));
                            }
                            return Err(format!("{name}: {err}"));
                        }
                    }
                }
                Some(CustomFieldEditor::Enum { def, value, .. }) => {
                    let parsed = match value {
                        Some(s) => Ok(Some(FieldValue::Str(s.clone()))),
                        None if def.required => Err("Required field.".to_string()),
                        None => Ok(None),
                    };
                    match parsed {
                        Ok(val) => {
                            let sent = value.clone();
                            if let Some(editor) = self.custom_fields.get_mut(&name) {
                                editor.set_error(None);
                            }
                            changes.fields.insert(name.clone(), val);
                            pending.enum_values.insert(name, sent);
                        }
                        Err(err) => {
                            if let Some(editor) = self.custom_fields.get_mut(&name) {
                                editor.set_error(Some(err.clone()));
                            }
                            return Err(format!("{name}: {err}"));
                        }
                    }
                }
                Some(CustomFieldEditor::List {
                    def,
                    items,
                    input,
                    cleared,
                    ..
                }) => {
                    let raw = input.read(cx).value().to_string();
                    if *cleared && items.is_empty() && raw.trim().is_empty() {
                        if def.required {
                            let err = "Required field.".to_string();
                            if let Some(editor) = self.custom_fields.get_mut(&name) {
                                editor.set_error(Some(err.clone()));
                            }
                            return Err(format!("{name}: {err}"));
                        }
                        if let Some(editor) = self.custom_fields.get_mut(&name) {
                            editor.set_error(None);
                        }
                        changes.fields.insert(name.clone(), None);
                        pending
                            .list_commits
                            .insert(name, (Vec::new(), Some(raw), true));
                    } else {
                        let items_clone = items.clone();
                        let merged = merge_list_items(&items_clone, &raw);
                        let sent_in = if raw.trim().is_empty() {
                            None
                        } else {
                            Some(raw)
                        };
                        if let Some(editor) = self.custom_fields.get_mut(&name) {
                            editor.set_error(None);
                        }
                        changes
                            .fields
                            .insert(name.clone(), Some(FieldValue::List(merged)));
                        pending
                            .list_commits
                            .insert(name, (items_clone, sent_in, false));
                    }
                }
                None => {}
            }
        }

        Ok((changes, pending))
    }

    pub fn build_single_field_change(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Option<(TaskChanges, PendingDetailSave)>, String> {
        let (parsed, raw_opt) = match self.custom_fields.get(name) {
            Some(CustomFieldEditor::Input { def, input, .. }) => {
                let raw = input.read(cx).value().to_string();
                (parse_field_input(def, &raw), Some(raw))
            }
            Some(CustomFieldEditor::Text { def, textarea, .. }) => {
                let raw = textarea.read(cx).value().to_string();
                (parse_field_input(def, &raw), Some(raw))
            }
            _ => return Err(format!("field `{name}` is not text-editable")),
        };

        match parsed {
            Ok(val) => {
                if val.as_ref() == self.detail.task.fields.get(name) {
                    if let Some(editor) = self.custom_fields.get_mut(name) {
                        editor.reset_from_value(self.detail.task.fields.get(name), window, cx);
                    }
                    return Ok(None);
                }
                if let Some(editor) = self.custom_fields.get_mut(name) {
                    editor.set_error(None);
                }
                let mut changes = TaskChanges::default();
                changes.fields.insert(name.to_string(), val);
                let mut pending = PendingDetailSave::default();
                if let Some(raw) = raw_opt {
                    pending.input_texts.insert(name.to_string(), raw);
                }
                Ok(Some((changes, pending)))
            }
            Err(err) => {
                if let Some(editor) = self.custom_fields.get_mut(name) {
                    editor.set_error(Some(err.clone()));
                }
                Err(err)
            }
        }
    }

    pub fn body_preview_text(&self, cx: &App) -> String {
        if self.body_dirty {
            self.body_textarea.read(cx).value().to_string()
        } else {
            self.detail.task.body.clone()
        }
    }

    pub fn set_field_error(&mut self, name: &str, err: Option<String>) {
        if let Some(editor) = self.custom_fields.get_mut(name) {
            editor.set_error(err);
        }
    }
}

pub fn format_field_edit_value(def: &FieldDef, value: Option<&FieldValue>) -> String {
    match value {
        None => String::new(),
        Some(FieldValue::Str(s)) | Some(FieldValue::Date(s)) => s.clone(),
        Some(v) => match def.ty {
            FieldType::ListStr => String::new(),
            _ => render_field_value(v),
        },
    }
}

pub fn field_placeholder(ty: &FieldType) -> &'static str {
    match ty {
        FieldType::Str => "Enter text",
        FieldType::Text => "Enter text…",
        FieldType::Int => "0",
        FieldType::Float => "0.0",
        FieldType::Date => "YYYY-MM-DD",
        FieldType::DateTime => "2026-08-10T14:30:00Z",
        FieldType::Bool => "",
        FieldType::Enum(_) => "Choose…",
        FieldType::ListStr => "Add item(s), comma-separated",
    }
}

pub fn parse_field_input(def: &FieldDef, raw: &str) -> Result<Option<FieldValue>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return if def.required {
            Err("Required field.".into())
        } else {
            Ok(None)
        };
    }
    match &def.ty {
        FieldType::Str => Ok(Some(FieldValue::Str(raw.to_string()))),
        FieldType::Text => Ok(Some(FieldValue::Str(raw.to_string()))),
        FieldType::Int => trimmed
            .parse::<i64>()
            .map(|n| Some(FieldValue::Int(n)))
            .map_err(|_| "Enter a whole number.".into()),
        FieldType::Float => trimmed
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(|n| Some(FieldValue::Float(n)))
            .ok_or_else(|| "Enter a finite number.".into()),
        FieldType::Date => trimmed
            .parse::<jiff::civil::Date>()
            .map(|_| Some(FieldValue::Date(trimmed.to_string())))
            .map_err(|_| "Use YYYY-MM-DD.".into()),
        FieldType::DateTime => trimmed
            .parse::<jiff::Timestamp>()
            .map(|_| Some(FieldValue::Date(trimmed.to_string())))
            .map_err(|_| "Use RFC 3339 timestamp, e.g. 2026-08-10T14:30:00Z.".into()),
        FieldType::Bool => match trimmed.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Ok(Some(FieldValue::Bool(true))),
            "false" | "0" | "no" => Ok(Some(FieldValue::Bool(false))),
            _ => Err("Enter true or false.".into()),
        },
        FieldType::Enum(allowed) => {
            if allowed.iter().any(|opt| opt == trimmed) {
                Ok(Some(FieldValue::Str(trimmed.to_string())))
            } else {
                Err(format!("Choose one of: {}", allowed.join(", ")))
            }
        }
        FieldType::ListStr => Ok(Some(FieldValue::List(parse_list_items(raw)))),
    }
}

pub fn parse_list_items(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for piece in raw.split(',') {
        let item = piece.trim();
        if !item.is_empty() && !out.iter().any(|existing: &String| existing == item) {
            out.push(item.to_string());
        }
    }
    out
}

pub fn merge_list_items(existing: &[String], raw: &str) -> Vec<String> {
    let mut out = existing.to_vec();
    for item in parse_list_items(raw) {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

fn format_timestamp(ts: jiff::Timestamp) -> String {
    let dt = ts
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .datetime();
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute()
    )
}

pub fn detail_prerequisite_candidates(
    detail: &TaskDetailData,
    project_tasks: &[TaskRow],
) -> Vec<TaskRow> {
    let self_uid = detail.task.uid.as_str();
    let existing: HashSet<String> = detail
        .task
        .depends_on
        .iter()
        .filter_map(|raw| {
            cadet_core::DependencyLink::parse(raw)
                .filter(|link| link.authority.is_local())
                .map(|link| link.uid.as_str().to_string())
        })
        .collect();
    project_tasks
        .iter()
        .filter(|row| row.summary.uid != self_uid && !existing.contains(&row.summary.uid))
        .cloned()
        .collect()
}

fn is_navigable_prerequisite(
    dep: &Dependency,
    model: &crate::state::AppModel,
    project_tasks: &[TaskRow],
) -> Option<TaskRef> {
    if matches!(
        dep.reason,
        Some(
            "missing"
                | "not_found_in_source"
                | "not_loaded_yet"
                | "unreadable_project"
                | "incomplete_snapshot"
                | "ambiguous_uid"
                | "invalid_uid"
        )
    ) {
        return None;
    }
    let uid = TaskUid::parse(&dep.uid)?;
    let row = match dep.project.as_deref() {
        Some(project_id) => model
            .project_snapshot(project_id)
            .and_then(|snap| snap.tasks.iter().find(|r| r.summary.uid == uid.as_str())),
        None => project_tasks.iter().find(|r| r.summary.uid == uid.as_str()),
    }?;
    Some(TaskRef {
        project_id: row.project_id.clone(),
        uid: row.summary.uid.clone(),
        key: row.summary.key.clone(),
    })
}

pub struct DetailViewProps<'a> {
    pub model: &'a crate::state::AppModel,
    pub task_ref: &'a TaskRef,
    pub editor: Option<&'a DetailEditorState>,
    pub project_tasks: &'a [TaskRow],
    pub today: jiff::civil::Date,
    // Why the task cannot be changed right now, as a banner.
    pub blocked: Option<AnyElement>,
    pub palette: &'a CadetPalette,
    pub pane_size: gpui::Size<gpui::Pixels>,
    pub weak: WeakEntity<CadetWindow>,
    pub cx: &'a App,
}

pub fn render_detail_view(props: DetailViewProps<'_>) -> AnyElement {
    let DetailViewProps {
        model,
        task_ref,
        editor,
        project_tasks,
        today,
        blocked,
        palette,
        pane_size,
        weak,
        cx,
    } = props;
    let is_blocked = blocked.is_some();

    let Some(editor) = editor else {
        return render_loading_detail(task_ref, palette, weak);
    };

    let detail = &editor.detail;
    let project_name = project_display_name(&detail.project, Some(&detail.config));
    let can_undo = detail.can_undo;
    let has_markdown_file =
        detail.project.backend == BackendKind::Markdown && detail.file_path.is_some();

    let remote_storage = model
        .project_snapshot(&detail.project.id)
        .and_then(|project| project.remote.as_ref())
        .and_then(|remote| remote.storage);

    let breadcrumb = render_breadcrumb(
        task_ref,
        &detail.project.id,
        &project_name,
        detail.project.backend,
        remote_storage,
        can_undo,
        has_markdown_file,
        is_blocked,
        super::sync::task_waiting(
            model,
            &task_ref.project_id,
            &task_ref.uid,
            model.project_snapshot(&task_ref.project_id),
            || format!("detail-sync-{}", task_ref.uid),
            palette,
        ),
        palette,
        &weak,
    );
    let conflict_banner = editor.conflict.as_ref().map(|conflict| {
        render_conflict_banner(editor, conflict, is_blocked, pane_size, palette, &weak, cx)
    });
    let main_col = render_main_column(editor, is_blocked, palette, &weak, cx);
    let right_sidebar = render_properties_sidebar(
        editor,
        model,
        project_tasks,
        today,
        is_blocked,
        palette,
        &weak,
    );

    v_flex()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .bg(palette.canvas)
        .child(breadcrumb)
        .when_some(blocked, |el, banner| {
            el.child(div().flex_shrink_0().px(px(16.)).py(px(8.)).child(banner))
        })
        .when_some(conflict_banner, |el, banner| el.child(banner))
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .w_full()
                .child(main_col)
                .child(right_sidebar),
        )
        .into_any_element()
}

fn render_loading_detail(
    task_ref: &TaskRef,
    palette: &CadetPalette,
    weak: WeakEntity<CadetWindow>,
) -> AnyElement {
    v_flex()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .bg(palette.canvas)
        .child(
            h_flex()
                .h(px(44.))
                .w_full()
                .flex_shrink_0()
                .px(px(16.))
                .border_b_1()
                .border_color(palette.border_subtle)
                .gap(px(10.))
                .items_center()
                .child(back_button(palette, weak))
                .child(project_monogram(
                    &task_ref.project_id,
                    &task_ref.key.prefix,
                    palette.is_dark,
                    16.,
                ))
                .child(
                    div()
                        .font_family(palette.mono_font)
                        .text_size(px(12.))
                        .text_color(palette.text_muted)
                        .child(super::sync::task_number(
                            &task_ref.key,
                            || format!("loading-number-{}", task_ref.uid),
                            palette,
                        )),
                ),
        )
        .child(
            div()
                .p(px(32.))
                .text_size(px(13.))
                .text_color(palette.text_muted)
                .child("Loading task…"),
        )
        .into_any_element()
}

fn back_button(palette: &CadetPalette, weak: WeakEntity<CadetWindow>) -> AnyElement {
    h_flex()
        .id("detail-back-btn")
        .h(px(26.))
        .px(px(8.))
        .gap(px(5.))
        .flex_shrink_0()
        .items_center()
        .rounded(px(5.))
        .border_1()
        .border_color(palette.border)
        .bg(palette.surface_elevated)
        .cursor_pointer()
        .hover(|s| s.bg(palette.surface_hover))
        .on_click(move |_, window, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.pop_detail(window, cx);
            });
        })
        .child(svg_icon(
            "icons/chevron-left.svg",
            13.,
            palette.text_secondary,
        ))
        .child(
            div()
                .text_size(px(12.))
                .text_color(palette.text_secondary)
                .child("Back"),
        )
        .child(kbd_hint("ESC", palette))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_breadcrumb(
    task_ref: &TaskRef,
    project_id: &str,
    project_name: &str,
    backend: BackendKind,
    remote_storage: Option<cadet_sources::StorageKind>,
    can_undo: bool,
    has_markdown_file: bool,
    blocked: bool,
    waiting: Option<AnyElement>,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let key_str = crate::task_changes::task_number_label(&task_ref.key);
    let key_for_copy = key_str.clone();
    let weak_copy = weak.clone();
    let weak_undo = weak.clone();
    let undo_project_id = project_id.to_string();
    let undo_tooltip: SharedString =
        format!("Undo last change in project \"{project_name}\" (⌘Z)").into();
    let weak_editor = weak.clone();
    let editor_ref = task_ref.clone();
    let weak_delete = weak.clone();
    let delete_ref = task_ref.clone();

    h_flex()
        .h(px(44.))
        .w_full()
        .flex_shrink_0()
        .px(px(16.))
        .border_b_1()
        .border_color(palette.border_subtle)
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            h_flex()
                .min_w_0()
                .gap(px(8.))
                .items_center()
                .child(back_button(palette, weak.clone()))
                .child(
                    h_flex()
                        .gap(px(6.))
                        .items_center()
                        .px(px(6.))
                        .py(px(3.))
                        .rounded(px(5.))
                        .bg(palette.surface)
                        .border_1()
                        .border_color(palette.border_subtle)
                        .child(project_monogram(
                            project_id,
                            &task_ref.key.prefix,
                            palette.is_dark,
                            14.,
                        ))
                        .child(
                            div()
                                .max_w(px(160.))
                                .truncate()
                                .text_size(px(12.))
                                .text_color(palette.text_secondary)
                                .child(project_name.to_string()),
                        ),
                )
                .child(
                    h_flex()
                        .id("detail-copy-key-btn")
                        .debug_selector(|| "detail-copy-key-btn".to_string())
                        .h(px(24.))
                        .px(px(7.))
                        .gap(px(5.))
                        .flex_shrink_0()
                        .items_center()
                        .rounded(px(5.))
                        .border_1()
                        .border_color(palette.border_subtle)
                        .bg(palette.surface)
                        .cursor_pointer()
                        .hover(|s| s.bg(palette.surface_hover))
                        .when(task_ref.key.number > 0, |item| {
                            item.on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    key_for_copy.clone(),
                                ));
                                let msg = format!("Copied {key_for_copy}");
                                let _ = weak_copy.update(cx, |this, cx| {
                                    this.show_notice(msg, false, cx);
                                });
                            })
                        })
                        .child(
                            div()
                                .font_family(palette.mono_font)
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.text_primary)
                                .child(super::sync::task_number(
                                    &task_ref.key,
                                    || format!("detail-number-{}", task_ref.uid),
                                    palette,
                                )),
                        )
                        .when(task_ref.key.number > 0, |item| {
                            item.child(svg_icon("icons/copy.svg", 11., palette.text_muted))
                        }),
                )
                .child(project_backend_pill(backend, remote_storage, palette, true))
                .when_some(waiting, |el, mark| el.child(mark)),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .gap(px(6.))
                .items_center()
                .when(can_undo, |el| {
                    el.child(
                        h_flex()
                            .id("detail-undo-project-btn")
                            .h(px(26.))
                            .px(px(8.))
                            .gap(px(5.))
                            .items_center()
                            .rounded(px(5.))
                            .border_1()
                            .border_color(palette.border)
                            .bg(palette.surface_elevated)
                            .cursor_pointer()
                            .tooltip(move |window, cx| {
                                Tooltip::new(undo_tooltip.clone()).build(window, cx)
                            })
                            .hover(|s| s.bg(palette.surface_hover))
                            .on_click(move |_, _, cx| {
                                let _ = weak_undo.update(cx, |this, cx| {
                                    this.request_undo_project(undo_project_id.clone(), cx);
                                });
                            })
                            .child(svg_icon("icons/undo-2.svg", 12., palette.text_secondary))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(palette.text_secondary)
                                    .child("Undo Project"),
                            ),
                    )
                })
                .when(has_markdown_file, |el| {
                    el.child(
                        h_flex()
                            .id("detail-open-editor-btn")
                            .h(px(26.))
                            .px(px(8.))
                            .gap(px(5.))
                            .items_center()
                            .rounded(px(5.))
                            .border_1()
                            .border_color(palette.border)
                            .bg(palette.surface_elevated)
                            .cursor_pointer()
                            .hover(|s| s.bg(palette.surface_hover))
                            .on_click(move |_, _, cx| {
                                let _ = weak_editor.update(cx, |this, cx| {
                                    this.open_external_editor(&editor_ref, cx);
                                });
                            })
                            .child(svg_icon(
                                "icons/external-link.svg",
                                12.,
                                palette.text_secondary,
                            ))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(palette.text_secondary)
                                    .child("Open in Editor"),
                            ),
                    )
                })
                .child(
                    clickable(
                        h_flex().id("detail-delete-btn"),
                        !blocked,
                        palette.danger.alpha(0.12),
                        move |window, cx| {
                            let _ = weak_delete.update(cx, |this, cx| {
                                this.open_delete_confirm(Some(delete_ref.clone()), window, cx);
                            });
                        },
                    )
                    .debug_selector(|| "detail-delete-btn".to_string())
                    .h(px(26.))
                    .px(px(8.))
                    .gap(px(5.))
                    .items_center()
                    .rounded(px(5.))
                    .border_1()
                    .border_color(palette.danger.alpha(0.35))
                    .bg(palette.surface_elevated)
                    .child(svg_icon("icons/trash.svg", 12., palette.danger))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(palette.danger)
                            .child("Delete"),
                    ),
                ),
        )
        .into_any_element()
}

fn build_detail_comparison_fields(
    editor: &DetailEditorState,
    other: Option<&Task>,
    cx: &App,
) -> Vec<ComparisonField> {
    let mine_title = FieldContent::from_text(editor.title_input.read(cx).value().to_string());
    let mine_body = FieldContent::from_text(editor.body_textarea.read(cx).value().to_string());
    let mut fields = Vec::new();

    if let Some(other_task) = other {
        let other_title = task_field_content(other_task, &TaskField::Title);
        if editor.title_dirty || mine_title != other_title {
            fields.push(ComparisonField {
                label: task_field_label(&TaskField::Title),
                mine: mine_title.clone(),
                other: Some(other_title),
            });
        }
        let other_body = task_field_content(other_task, &TaskField::Description);
        if editor.body_dirty || mine_body != other_body {
            fields.push(ComparisonField {
                label: task_field_label(&TaskField::Description),
                mine: mine_body.clone(),
                other: Some(other_body),
            });
        }
        for field in [
            TaskField::State,
            TaskField::Priority,
            TaskField::Due,
            TaskField::Tags,
            TaskField::Prerequisites,
            TaskField::Parent,
        ] {
            let mine_val = task_field_content(&editor.detail.task, &field);
            let other_val = task_field_content(other_task, &field);
            if mine_val != other_val {
                fields.push(ComparisonField {
                    label: task_field_label(&field),
                    mine: mine_val,
                    other: Some(other_val),
                });
            }
        }
        let mut custom_names: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for def in &editor.detail.config.fields {
            if seen.insert(def.name.clone()) {
                custom_names.push(def.name.clone());
            }
        }
        for name in editor
            .detail
            .task
            .fields
            .keys()
            .chain(other_task.fields.keys())
        {
            if seen.insert(name.clone()) {
                custom_names.push(name.clone());
            }
        }
        for name in custom_names {
            let is_dirty = editor
                .custom_fields
                .get(&name)
                .is_some_and(CustomFieldEditor::is_dirty);
            let mine_val = editor.custom_fields.get(&name).map_or_else(
                || task_field_content(&editor.detail.task, &TaskField::Custom(name.clone())),
                |ed| ed.current_content(cx),
            );
            let other_val = task_field_content(other_task, &TaskField::Custom(name.clone()));
            if is_dirty || mine_val != other_val {
                fields.push(ComparisonField {
                    label: name,
                    mine: mine_val,
                    other: Some(other_val),
                });
            }
        }
        if fields.is_empty() {
            fields.push(ComparisonField {
                label: task_field_label(&TaskField::Title),
                mine: mine_title,
                other: Some(task_field_content(other_task, &TaskField::Title)),
            });
            let other_body = task_field_content(other_task, &TaskField::Description);
            if mine_body != FieldContent::Empty || other_body != FieldContent::Empty {
                fields.push(ComparisonField {
                    label: task_field_label(&TaskField::Description),
                    mine: mine_body,
                    other: Some(other_body),
                });
            }
        }
    } else {
        if editor.title_dirty {
            fields.push(ComparisonField {
                label: task_field_label(&TaskField::Title),
                mine: mine_title.clone(),
                other: None,
            });
        }
        if editor.body_dirty {
            fields.push(ComparisonField {
                label: task_field_label(&TaskField::Description),
                mine: mine_body.clone(),
                other: None,
            });
        }
        let mut seen_custom = BTreeSet::new();
        for def in &editor.detail.config.fields {
            seen_custom.insert(def.name.as_str());
            if let Some(ed) = editor.custom_fields.get(&def.name)
                && ed.is_dirty()
            {
                fields.push(ComparisonField {
                    label: def.name.clone(),
                    mine: ed.current_content(cx),
                    other: None,
                });
            }
        }
        for (name, ed) in &editor.custom_fields {
            if !seen_custom.contains(name.as_str()) && ed.is_dirty() {
                fields.push(ComparisonField {
                    label: name.clone(),
                    mine: ed.current_content(cx),
                    other: None,
                });
            }
        }
        if fields.is_empty() {
            fields.push(ComparisonField {
                label: task_field_label(&TaskField::Title),
                mine: mine_title,
                other: None,
            });
            if mine_body != FieldContent::Empty {
                fields.push(ComparisonField {
                    label: task_field_label(&TaskField::Description),
                    mine: mine_body,
                    other: None,
                });
            }
        }
    }

    fields
}

fn render_conflict_banner(
    editor: &DetailEditorState,
    conflict: &ExternalConflict,
    blocked: bool,
    pane_size: gpui::Size<gpui::Pixels>,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
    cx: &App,
) -> AnyElement {
    let weak_retry = weak.clone();
    let weak_reload = weak.clone();
    let weak_keep = weak.clone();
    let is_remote = editor.detail.project.backend == BackendKind::Remote;
    let other_source = if is_remote {
        OtherSource::Server
    } else {
        OtherSource::Disk
    };
    let shown_revision = conflict
        .latest_detail
        .as_ref()
        .map(|detail| detail.revision.clone());
    let has_other = shown_revision.is_some();
    let can_retry_load = !has_other && editor.conflict_load_error.is_some();
    let reload_revision = shown_revision.clone();
    let keep_revision = shown_revision;

    let (msg, other_version) = match (
        &conflict.latest_detail,
        editor.conflict_load_gone,
        &editor.conflict_load_error,
    ) {
        (Some(_), _, _) => (
            if is_remote {
                "Modified on the server — compare versions before reloading or keeping your edits."
            } else {
                "Modified externally — compare versions before reloading or keeping your edits."
            },
            OtherVersion::Available,
        ),
        (None, true, _) => (
            if is_remote {
                "This task is no longer available on the server — copy any text you want to keep."
            } else {
                "This task is no longer available on disk — copy any text you want to keep."
            },
            OtherVersion::Missing(
                if is_remote {
                    "This task is no longer available on the server."
                } else {
                    "This task is no longer available on disk."
                }
                .into(),
            ),
        ),
        (None, false, Some(err)) => (
            if is_remote {
                "Modified on the server — could not load the latest version."
            } else {
                "Modified externally — could not load the latest version."
            },
            OtherVersion::Error(format!("Could not read the latest version. {err}")),
        ),
        (None, false, None) => (
            if is_remote {
                "Modified on the server — loading the latest version before you choose."
            } else {
                "Modified externally — loading the latest version before you choose."
            },
            OtherVersion::Loading(
                if is_remote {
                    "Loading the server’s version…"
                } else {
                    "Loading the version on disk…"
                }
                .into(),
            ),
        ),
    };
    let fields = build_detail_comparison_fields(
        editor,
        conflict.latest_detail.as_ref().map(|detail| &detail.task),
        cx,
    );
    let accent = palette.accent;
    let available_width = (f32::from(pane_size.width) - 32.0).max(0.0);
    let max_body_height = (f32::from(pane_size.height) - 300.0).clamp(96.0, 260.0);
    let keep_enabled = !blocked && has_other;

    v_flex()
        .id("detail-conflict-banner")
        .debug_selector(|| "detail-conflict-banner".into())
        .w_full()
        .flex_shrink_0()
        .px(px(16.))
        .py(px(10.))
        .gap(px(8.))
        .border_b_1()
        .border_color(palette.warning.alpha(0.45))
        .bg(palette
            .warning
            .alpha(if palette.is_dark { 0.14 } else { 0.1 }))
        .child(
            h_flex()
                .w_full()
                .min_w_0()
                .flex_wrap()
                .gap(px(8.))
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .flex_1()
                        .min_w(px(180.))
                        .gap(px(8.))
                        .items_center()
                        .child(svg_icon("icons/triangle-alert.svg", 14., palette.warning))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.text_primary)
                                .child(msg),
                        ),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .flex_wrap()
                        .gap(px(6.))
                        .when(can_retry_load, |row| {
                            row.child(
                                clickable(
                                    div()
                                        .id("detail-conflict-retry-btn")
                                        .debug_selector(|| "detail-conflict-retry-btn".into())
                                        .role(Role::Button)
                                        .aria_label("Retry loading comparison")
                                        .focusable()
                                        .tab_stop(true)
                                        .focus_visible(move |style| style.border_color(accent)),
                                    true,
                                    palette.surface_hover,
                                    move |_, cx| {
                                        let _ = weak_retry.update(cx, |this, cx| {
                                            this.retry_detail_conflict_load(cx);
                                        });
                                    },
                                )
                                .h(px(24.))
                                .px(px(9.))
                                .rounded(px(5.))
                                .border_1()
                                .border_color(palette.border_strong)
                                .bg(palette.surface_elevated)
                                .flex()
                                .items_center()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.text_primary)
                                .child("Retry load"),
                            )
                        })
                        .child(
                            clickable(
                                div()
                                    .id("detail-conflict-reload-btn")
                                    .debug_selector(|| "detail-conflict-reload-btn".into())
                                    .role(Role::Button)
                                    .aria_label("Reload")
                                    .when(has_other, |el| {
                                        el.focusable()
                                            .tab_stop(true)
                                            .focus_visible(move |style| style.border_color(accent))
                                    }),
                                has_other,
                                palette.surface_hover,
                                move |window, cx| {
                                    if let Some(revision) = reload_revision.as_ref() {
                                        let _ = weak_reload.update(cx, |this, cx| {
                                            this.reload_shown_detail_conflict(
                                                revision.clone(),
                                                window,
                                                cx,
                                            );
                                        });
                                    }
                                },
                            )
                            .h(px(24.))
                            .px(px(9.))
                            .rounded(px(5.))
                            .border_1()
                            .border_color(palette.border_strong)
                            .bg(palette.surface_elevated)
                            .flex()
                            .items_center()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_primary)
                            .child("Reload"),
                        )
                        .child(
                            clickable(
                                div()
                                    .id("detail-conflict-keep-btn")
                                    .debug_selector(|| "detail-conflict-keep-btn".into())
                                    .role(Role::Button)
                                    .aria_label("Keep Mine")
                                    .when(keep_enabled, |el| {
                                        el.focusable()
                                            .tab_stop(true)
                                            .focus_visible(move |style| style.border_color(accent))
                                    }),
                                keep_enabled,
                                palette.warning,
                                move |window, cx| {
                                    if let Some(revision) = keep_revision.as_ref() {
                                        let _ = weak_keep.update(cx, |this, cx| {
                                            this.keep_mine_shown_detail_conflict(
                                                revision.clone(),
                                                window,
                                                cx,
                                            );
                                        });
                                    }
                                },
                            )
                            .h(px(24.))
                            .px(px(9.))
                            .rounded(px(5.))
                            .border_1()
                            .border_color(palette.warning)
                            .bg(palette.warning)
                            .flex()
                            .items_center()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if palette.is_dark {
                                palette.canvas
                            } else {
                                palette.accent_foreground
                            })
                            .child("Keep Mine"),
                        ),
                ),
        )
        .child(render_comparison(ConflictComparisonProps {
            scope: "detail-conflict".into(),
            mine_label: "Yours",
            other_source,
            fields,
            other_version,
            available_width,
            max_body_height,
            palette,
            weak: weak.clone(),
        }))
        .into_any_element()
}

fn render_main_column(
    editor: &DetailEditorState,
    blocked: bool,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
    cx: &App,
) -> AnyElement {
    let can_edit_body = !blocked || editor.body_dirty;
    let weak_title_save = weak.clone();
    let weak_title_discard = weak.clone();
    let weak_toggle_preview = weak.clone();
    let weak_toggle_edit = weak.clone();
    let weak_body_click = weak.clone();
    let weak_body_save = weak.clone();
    let weak_body_cancel = weak.clone();
    let weak_body_discard = weak.clone();

    let body_preview = editor.body_preview_text(cx);
    let md_id: SharedString = format!("detail-body-md-{}", editor.detail.task.uid.as_str()).into();

    div()
        .id("detail-main-scroll")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .overflow_y_scroll()
        .child(
            v_flex()
                .w_full()
                .max_w(px(720.))
                .mx_auto()
                .px(px(32.))
                .py(px(24.))
                .gap(px(22.))
                .child(
                    v_flex()
                        .gap(px(6.))
                        .child(
                            div().id("detail-title-wrapper").w_full().child(
                                Input::new(&editor.title_input)
                                    .readonly(blocked && !editor.title_dirty)
                                    .appearance(false)
                                    .bordered(false)
                                    .h(px(36.))
                                    .py(px(4.))
                                    .text_size(px(20.))
                                    .line_height(px(28.))
                                    .font_weight(FontWeight::SEMIBOLD),
                            ),
                        )
                        .when_some(editor.title_error.clone(), |el, err| {
                            el.child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(palette.danger)
                                    .child(err),
                            )
                        })
                        .when(editor.title_dirty, |el| {
                            let can_save = editor.title_error.is_none() && !blocked;
                            el.child(
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(
                                        h_flex()
                                            .gap(px(5.))
                                            .items_center()
                                            .child(
                                                div()
                                                    .size(px(6.))
                                                    .rounded_full()
                                                    .bg(palette.warning),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(palette.text_muted)
                                                    .child(if blocked {
                                                        "Unsaved title · saving is off for now"
                                                    } else {
                                                        "Unsaved title"
                                                    }),
                                            ),
                                    )
                                    .child(mini_button(
                                        "detail-title-discard-btn",
                                        "Discard",
                                        false,
                                        true,
                                        palette,
                                        move |window, cx| {
                                            let _ = weak_title_discard.update(cx, |this, cx| {
                                                this.discard_detail_title(window, cx);
                                            });
                                        },
                                    ))
                                    .child(mini_button(
                                        "detail-title-save-btn",
                                        "Save Title",
                                        can_save,
                                        !blocked,
                                        palette,
                                        move |window, cx| {
                                            let _ = weak_title_save.update(cx, |this, cx| {
                                                this.commit_detail_title(window, cx);
                                            });
                                        },
                                    )),
                            )
                        }),
                )
                .child(div().w_full().h(px(1.)).bg(palette.border_subtle))
                .child(
                    v_flex()
                        .gap(px(10.))
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .child(
                                    h_flex()
                                        .gap(px(8.))
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(palette.text_secondary)
                                                .child("Description"),
                                        )
                                        .when(editor.body_dirty, |el| {
                                            el.child(
                                                h_flex()
                                                    .gap(px(4.))
                                                    .items_center()
                                                    .px(px(6.))
                                                    .py(px(1.))
                                                    .rounded(px(4.))
                                                    .bg(palette.warning.alpha(0.14))
                                                    .child(
                                                        div()
                                                            .size(px(5.))
                                                            .rounded_full()
                                                            .bg(palette.warning),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.))
                                                            .text_color(palette.warning)
                                                            .child("Unsaved"),
                                                    ),
                                            )
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .gap(px(4.))
                                        .items_center()
                                        .child(
                                            h_flex()
                                                .p(px(2.))
                                                .gap(px(2.))
                                                .rounded(px(6.))
                                                .border_1()
                                                .border_color(palette.border)
                                                .bg(palette.surface)
                                                .child(mode_tab_button(
                                                    "detail-body-preview-btn",
                                                    "icons/eye.svg",
                                                    "Preview",
                                                    !editor.body_editing,
                                                    true,
                                                    palette,
                                                    move |window, cx| {
                                                        let _ = weak_toggle_preview.update(
                                                            cx,
                                                            |this, cx| {
                                                                this.set_detail_body_editing(
                                                                    false, window, cx,
                                                                );
                                                            },
                                                        );
                                                    },
                                                ))
                                                .child(mode_tab_button(
                                                    "detail-body-edit-btn",
                                                    "icons/pencil.svg",
                                                    "Edit",
                                                    editor.body_editing,
                                                    can_edit_body,
                                                    palette,
                                                    move |window, cx| {
                                                        let _ = weak_toggle_edit.update(
                                                            cx,
                                                            |this, cx| {
                                                                this.set_detail_body_editing(
                                                                    true, window, cx,
                                                                );
                                                            },
                                                        );
                                                    },
                                                )),
                                        )
                                        .child(kbd_hint("E", palette)),
                                ),
                        )
                        .child(if editor.body_editing {
                            v_flex()
                                .w_full()
                                .gap(px(8.))
                                .child(
                                    Textarea::new(&editor.body_textarea)
                                        .readonly(blocked && !editor.body_dirty)
                                        .h(px(300.)),
                                )
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(palette.text_muted)
                                                .child(if blocked {
                                                    "Saving is off for now · Esc for preview"
                                                } else {
                                                    "⌘Enter to save · Esc for preview"
                                                }),
                                        )
                                        .child(
                                            h_flex()
                                                .gap(px(6.))
                                                .when(editor.body_dirty, |el| {
                                                    el.child(mini_button(
                                                        "detail-body-discard-btn",
                                                        "Discard",
                                                        false,
                                                        true,
                                                        palette,
                                                        move |window, cx| {
                                                            let _ = weak_body_discard.update(
                                                                cx,
                                                                |this, cx| {
                                                                    this.discard_detail_body(
                                                                        window, cx,
                                                                    );
                                                                },
                                                            );
                                                        },
                                                    ))
                                                })
                                                .child(mini_button(
                                                    "detail-body-cancel-btn",
                                                    "Cancel",
                                                    false,
                                                    true,
                                                    palette,
                                                    move |window, cx| {
                                                        let _ = weak_body_cancel.update(
                                                            cx,
                                                            |this, cx| {
                                                                this.set_detail_body_editing(
                                                                    false, window, cx,
                                                                );
                                                            },
                                                        );
                                                    },
                                                ))
                                                .child(mini_button(
                                                    "detail-body-save-btn",
                                                    "Save",
                                                    editor.body_dirty && !blocked,
                                                    !blocked,
                                                    palette,
                                                    move |window, cx| {
                                                        let _ = weak_body_save.update(
                                                            cx,
                                                            |this, cx| {
                                                                this.commit_detail_body(
                                                                    true, window, cx,
                                                                );
                                                            },
                                                        );
                                                    },
                                                )),
                                        ),
                                )
                                .into_any_element()
                        } else {
                            let preview_content = if body_preview.trim().is_empty() {
                                clickable(
                                    div().id("detail-body-empty"),
                                    can_edit_body,
                                    palette.surface_hover,
                                    move |window, cx| {
                                        let _ = weak_body_click.update(cx, |this, cx| {
                                            this.set_detail_body_editing(true, window, cx);
                                        });
                                    },
                                )
                                .w_full()
                                .px(px(12.))
                                .py(px(16.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(palette.border_subtle)
                                .bg(palette.surface.alpha(0.5))
                                .text_size(px(13.))
                                .text_color(palette.text_muted)
                                .child(if blocked {
                                    "No description."
                                } else {
                                    "No description yet. Press E or click to add Markdown."
                                })
                                .into_any_element()
                            } else {
                                div()
                                    .w_full()
                                    .rounded(px(6.))
                                    .text_size(px(13.))
                                    .text_color(palette.text_primary)
                                    .child(TextView::markdown(md_id, body_preview).selectable(true))
                                    .into_any_element()
                            };
                            v_flex()
                                .w_full()
                                .gap(px(10.))
                                .child(preview_content)
                                .when(editor.body_dirty, |el| {
                                    let weak_save_preview = weak.clone();
                                    let weak_discard_preview = weak.clone();
                                    el.child(
                                        h_flex()
                                            .gap(px(6.))
                                            .items_center()
                                            .child(mini_button(
                                                "detail-preview-discard-btn",
                                                "Discard",
                                                false,
                                                true,
                                                palette,
                                                move |window, cx| {
                                                    let _ = weak_discard_preview.update(
                                                        cx,
                                                        |this, cx| {
                                                            this.discard_detail_body(window, cx);
                                                        },
                                                    );
                                                },
                                            ))
                                            .child(mini_button(
                                                "detail-preview-save-btn",
                                                "Save Description",
                                                !blocked,
                                                !blocked,
                                                palette,
                                                move |window, cx| {
                                                    let _ =
                                                        weak_save_preview.update(cx, |this, cx| {
                                                            this.commit_detail_body(
                                                                true, window, cx,
                                                            );
                                                        });
                                                },
                                            )),
                                    )
                                })
                                .into_any_element()
                        }),
                ),
        )
        .into_any_element()
}

fn mode_tab_button(
    id: &'static str,
    icon_path: &'static str,
    label: &'static str,
    active: bool,
    enabled: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let hover = if active {
        palette.surface_selected
    } else {
        palette.surface_hover
    };
    clickable(h_flex().id(id), enabled, hover, on_click)
        .h(px(22.))
        .px(px(7.))
        .gap(px(4.))
        .items_center()
        .rounded(px(4.))
        .bg(if active {
            palette.surface_selected
        } else {
            palette.surface
        })
        .child(svg_icon(
            icon_path,
            11.,
            if active {
                palette.text_primary
            } else {
                palette.text_muted
            },
        ))
        .child(
            div()
                .text_size(px(11.))
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if active {
                    palette.text_primary
                } else {
                    palette.text_muted
                })
                .child(label),
        )
        .into_any_element()
}

fn mini_button(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    primary: bool,
    enabled: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let hover = if primary {
        palette.accent_hover
    } else {
        palette.surface_hover
    };
    clickable(div().id(id), enabled, hover, on_click)
        .h(px(24.))
        .px(px(9.))
        .rounded(px(5.))
        .border_1()
        .border_color(if primary {
            palette.accent
        } else {
            palette.border
        })
        .bg(if primary {
            palette.accent
        } else {
            palette.surface_elevated
        })
        .flex()
        .items_center()
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(if primary {
            palette.accent_foreground
        } else {
            palette.text_secondary
        })
        .child(label)
        .into_any_element()
}

fn render_properties_sidebar(
    editor: &DetailEditorState,
    model: &crate::state::AppModel,
    project_tasks: &[TaskRow],
    today: jiff::civil::Date,
    blocked: bool,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let task = crate::task_changes::detail_task(model, &editor.detail);
    let detail = &editor.detail;
    let projected_detail =
        crate::task_changes::has_projected_links(model, detail, &task).then(|| {
            let (dependencies, hierarchy) = crate::task_changes::detail_links(model, detail, &task);
            TaskDetailData {
                task: task.as_ref().clone(),
                dependencies,
                hierarchy,
                ..detail.clone()
            }
        });
    let detail = projected_detail.as_ref().unwrap_or(detail);
    let task = &task;
    let cfg = &detail.config;

    let state_cat = state_status_category(&task.state, false, Some(cfg));
    let due_color = match task.due.as_deref() {
        None => palette.text_muted,
        Some(raw) => {
            if cfg.workflow.terminal.contains(&task.state) {
                palette.text_muted
            } else {
                match canonical_due_date(raw) {
                    Ok(canon) if canon.as_str() < today.to_string().as_str() => palette.due_overdue,
                    Ok(canon) if canon == today.to_string() => palette.due_today,
                    _ => palette.due_upcoming,
                }
            }
        }
    };
    let due_label = task
        .due
        .as_deref()
        .map(|raw| format_due_label(raw, today))
        .unwrap_or_else(|| "None".into());

    let weak_state = weak.clone();
    let weak_prio = weak.clone();
    let weak_due = weak.clone();
    let weak_tags = weak.clone();
    let weak_add_prereq = weak.clone();

    div()
        .id("detail-sidebar-scroll")
        .w(px(280.))
        .flex_shrink_0()
        .min_h_0()
        .h_full()
        .overflow_y_scroll()
        .border_l_1()
        .border_color(palette.border_subtle)
        .bg(palette.sidebar)
        .child(
            v_flex()
                .w_full()
                .child(
                    v_flex()
                        .w_full()
                        .px(px(16.))
                        .py(px(14.))
                        .gap(px(10.))
                        .border_b_1()
                        .border_color(palette.border_subtle)
                        .child(section_label("Properties", palette))
                        .child(property_row(
                            "detail-prop-state",
                            "State",
                            "S",
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .child(status_glyph(state_cat, palette, 13.))
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(12.))
                                        .text_color(palette.text_primary)
                                        .child(task.state.clone()),
                                )
                                .into_any_element(),
                            !blocked,
                            palette,
                            move |window, cx| {
                                let _ = weak_state.update(cx, |this, cx| {
                                    this.open_state_picker(window, cx);
                                });
                            },
                        ))
                        .child(property_row(
                            "detail-prop-priority",
                            "Priority",
                            "P",
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .child(priority_icon(&task.priority, &cfg.priorities, palette, 13.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(palette.text_primary)
                                        .child(priority_label(&task.priority)),
                                )
                                .into_any_element(),
                            !blocked,
                            palette,
                            move |window, cx| {
                                let _ = weak_prio.update(cx, |this, cx| {
                                    this.open_priority_picker(window, cx);
                                });
                            },
                        ))
                        .child(property_row(
                            "detail-prop-due",
                            "Due",
                            "D",
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .child(svg_icon("icons/calendar.svg", 12., due_color))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(due_color)
                                        .child(due_label),
                                )
                                .into_any_element(),
                            !blocked,
                            palette,
                            move |window, cx| {
                                let _ = weak_due.update(cx, |this, cx| {
                                    this.open_due_picker(window, cx);
                                });
                            },
                        ))
                        .child(
                            v_flex()
                                .gap(px(6.))
                                .pt(px(2.))
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            h_flex()
                                                .gap(px(5.))
                                                .items_center()
                                                .child(svg_icon(
                                                    "icons/tag.svg",
                                                    11.,
                                                    palette.text_muted,
                                                ))
                                                .child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .text_color(palette.text_muted)
                                                        .child("Tags"),
                                                ),
                                        )
                                        .child(
                                            clickable(
                                                h_flex().id("detail-edit-tags-btn"),
                                                !blocked,
                                                palette.surface_hover,
                                                move |window, cx| {
                                                    let _ = weak_tags.update(cx, |this, cx| {
                                                        this.open_tag_picker(window, cx);
                                                    });
                                                },
                                            )
                                            .gap(px(4.))
                                            .items_center()
                                            .px(px(5.))
                                            .py(px(2.))
                                            .rounded(px(4.))
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(palette.text_secondary)
                                                    .child("Edit"),
                                            )
                                            .child(kbd_hint("T", palette)),
                                        ),
                                )
                                .child(if task.tags.is_empty() {
                                    div()
                                        .text_size(px(11.))
                                        .text_color(palette.text_muted)
                                        .child("No tags")
                                        .into_any_element()
                                } else {
                                    h_flex()
                                        .flex_wrap()
                                        .gap(px(4.))
                                        .children(task.tags.iter().enumerate().map(|(idx, tag)| {
                                            let tag_remove = tag.clone();
                                            let weak_rm = weak.clone();
                                            h_flex()
                                                .h(px(20.))
                                                .pl(px(6.))
                                                .pr(px(3.))
                                                .gap(px(3.))
                                                .items_center()
                                                .rounded(px(4.))
                                                .border_1()
                                                .border_color(palette.border)
                                                .bg(palette.surface_elevated)
                                                .child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .text_color(palette.text_secondary)
                                                        .child(format!("#{tag}")),
                                                )
                                                .child(
                                                    clickable(
                                                        div().id(format!(
                                                            "detail-rm-tag-{idx}-{tag}"
                                                        )),
                                                        !blocked,
                                                        palette.surface_hover,
                                                        move |_, cx| {
                                                            let _ =
                                                                weak_rm.update(cx, |this, cx| {
                                                                    this.remove_detail_tag(
                                                                        &tag_remove,
                                                                        cx,
                                                                    );
                                                                });
                                                        },
                                                    )
                                                    .size(px(14.))
                                                    .rounded(px(3.))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(svg_icon(
                                                        "icons/x.svg",
                                                        9.,
                                                        palette.text_muted,
                                                    )),
                                                )
                                        }))
                                        .into_any_element()
                                }),
                        ),
                )
                .child(
                    v_flex()
                        .w_full()
                        .px(px(16.))
                        .py(px(14.))
                        .gap(px(8.))
                        .border_b_1()
                        .border_color(palette.border_subtle)
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .child(
                                    h_flex()
                                        .gap(px(6.))
                                        .items_center()
                                        .child(svg_icon(
                                            "icons/link-2.svg",
                                            12.,
                                            palette.text_muted,
                                        ))
                                        .child(section_label("Prerequisites", palette))
                                        .child(
                                            div()
                                                .font_family(palette.mono_font)
                                                .text_size(px(10.))
                                                .text_color(palette.text_muted)
                                                .child(detail.dependencies.len().to_string()),
                                        ),
                                )
                                .child(
                                    clickable(
                                        h_flex().id("detail-add-prereq-btn"),
                                        !blocked,
                                        palette.surface_hover,
                                        move |window, cx| {
                                            let _ = weak_add_prereq.update(cx, |this, cx| {
                                                this.open_add_prerequisite_picker(window, cx);
                                            });
                                        },
                                    )
                                    .h(px(22.))
                                    .px(px(6.))
                                    .gap(px(3.))
                                    .items_center()
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(palette.border)
                                    .bg(palette.surface_elevated)
                                    .child(svg_icon("icons/plus.svg", 10., palette.text_secondary))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(palette.text_secondary)
                                            .child("Add"),
                                    ),
                                ),
                        )
                        .child(if detail.dependencies.is_empty() {
                            div()
                                .text_size(px(11.))
                                .text_color(palette.text_muted)
                                .child("No prerequisites.")
                                .into_any_element()
                        } else {
                            v_flex()
                                .gap(px(5.))
                                .children(detail.dependencies.iter().enumerate().map(
                                    |(idx, dep)| {
                                        render_prerequisite_row(
                                            idx,
                                            dep,
                                            detail,
                                            model,
                                            project_tasks,
                                            blocked,
                                            palette,
                                            weak,
                                        )
                                    },
                                ))
                                .into_any_element()
                        }),
                )
                .child(super::subtasks::section(
                    detail,
                    model,
                    editor.show_finished,
                    blocked,
                    palette,
                    weak,
                ))
                .when(!editor.custom_fields.is_empty(), |el| {
                    el.child(
                        v_flex()
                            .w_full()
                            .px(px(16.))
                            .py(px(14.))
                            .gap(px(12.))
                            .border_b_1()
                            .border_color(palette.border_subtle)
                            .child(section_label("Custom Fields", palette))
                            .children(editor.custom_fields.iter().map(|(name, field_editor)| {
                                render_custom_field(
                                    name,
                                    field_editor,
                                    editor.detail.task.fields.contains_key(name),
                                    blocked,
                                    palette,
                                    weak,
                                )
                            })),
                    )
                })
                .child(render_metadata_footer(
                    task,
                    &editor.detail.file_path,
                    palette,
                    weak,
                )),
        )
        .into_any_element()
}

pub(crate) fn section_label(text: &'static str, palette: &CadetPalette) -> AnyElement {
    div()
        .text_size(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(palette.text_muted)
        .child(text)
        .into_any_element()
}

fn property_row(
    id: &'static str,
    label: &'static str,
    hint: &'static str,
    value: AnyElement,
    enabled: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    clickable(h_flex().id(id), enabled, palette.surface_hover, on_click)
        .w_full()
        .min_h(px(28.))
        .px(px(6.))
        .py(px(3.))
        .gap(px(8.))
        .items_center()
        .justify_between()
        .rounded(px(5.))
        .child(
            div()
                .w(px(64.))
                .flex_shrink_0()
                .text_size(px(12.))
                .text_color(palette.text_muted)
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(value))
        .child(kbd_hint(hint, palette))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_prerequisite_row(
    idx: usize,
    dep: &Dependency,
    detail: &TaskDetailData,
    model: &crate::state::AppModel,
    project_tasks: &[TaskRow],
    blocked: bool,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let category = match dep.reason {
        None => StatusCategory::Terminal,
        Some(
            "missing"
            | "not_found_in_source"
            | "not_loaded_yet"
            | "unreadable_project"
            | "incomplete_snapshot"
            | "cycle"
            | "ambiguous_uid"
            | "invalid_dependency"
            | "invalid_uid",
        ) => StatusCategory::Blocked,
        Some(_) => dep
            .state
            .as_deref()
            .map(|s| state_status_category(s, false, Some(&detail.config)))
            .unwrap_or(StatusCategory::Blocked),
    };
    let raw_key = dep
        .key
        .as_deref()
        .and_then(cadet_core::TaskKey::parse)
        .map_or_else(
            || {
                dep.key.clone().unwrap_or_else(|| {
                    if dep.uid.len() > 10 {
                        format!("{}…", &dep.uid[..10])
                    } else {
                        dep.uid.clone()
                    }
                })
            },
            |key| crate::task_changes::task_number_label(&key),
        );
    let key_text = match &dep.project {
        Some(proj) => format!("{proj}/{raw_key}"),
        None => raw_key,
    };
    let title_text = dep.title.clone().unwrap_or_else(|| match dep.reason {
        Some("not_loaded_yet") => "Not loaded yet".to_string(),
        Some("not_found_in_source") => "Not found in source".to_string(),
        Some("unreadable_project") => "Unreachable or unreadable".to_string(),
        Some("incomplete_snapshot") => "Incomplete project snapshot".to_string(),
        Some("ambiguous_uid") => "Ambiguous task UID".to_string(),
        _ => "Missing task".to_string(),
    });
    let nav_ref = is_navigable_prerequisite(dep, model, project_tasks);
    let weak_nav = weak.clone();
    let target_rm = detail
        .task
        .depends_on
        .get(idx)
        .cloned()
        .unwrap_or_else(|| dep.uid.clone());
    let weak_rm = weak.clone();
    let reason = dep.reason;
    let uid_id = dep.uid.clone();
    let rm_selector = format!("detail-remove-prereq-{idx}-{uid_id}");

    let mut content = h_flex()
        .id(format!("detail-prereq-nav-{idx}-{uid_id}"))
        .flex_1()
        .min_w_0()
        .gap(px(6.))
        .items_center()
        .child(status_glyph(category, palette, 13.))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(1.))
                .child(
                    h_flex()
                        .min_w_0()
                        .w_full()
                        .gap(px(5.))
                        .items_center()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(palette.mono_font)
                                .text_size(px(11.))
                                .text_color(palette.text_secondary)
                                .child(key_text),
                        )
                        .when_some(reason, |el, r| {
                            el.child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(4.))
                                    .py(px(1.))
                                    .rounded(px(3.))
                                    .bg(palette.status_blocked.alpha(0.16))
                                    .text_size(px(10.))
                                    .line_height(px(12.))
                                    .text_color(palette.status_blocked)
                                    .child(r),
                            )
                        }),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(11.))
                        .text_color(if nav_ref.is_some() {
                            palette.text_primary
                        } else {
                            palette.text_muted
                        })
                        .child(title_text),
                ),
        );

    if let Some(target_ref) = nav_ref {
        content = content.cursor_pointer().on_click(move |_, window, cx| {
            let _ = weak_nav.update(cx, |this, cx| {
                this.navigate_to_prerequisite(target_ref.clone(), window, cx);
            });
        });
    }

    h_flex()
        .w_full()
        .px(px(7.))
        .py(px(5.))
        .gap(px(6.))
        .items_center()
        .rounded(px(5.))
        .border_1()
        .border_color(palette.border_subtle)
        .bg(palette.surface)
        .hover(|s| s.bg(palette.surface_hover))
        .child(content)
        .child(
            clickable(
                div()
                    .id(format!("detail-remove-prereq-{idx}-{uid_id}"))
                    .debug_selector(move || rm_selector.clone()),
                !blocked,
                palette.danger.alpha(0.16),
                move |_, cx| {
                    let _ = weak_rm.update(cx, |this, cx| {
                        this.request_remove_stored_prerequisite(target_rm.clone(), cx);
                    });
                },
            )
            .size(px(20.))
            .flex_shrink_0()
            .rounded(px(4.))
            .flex()
            .items_center()
            .justify_center()
            .child(svg_icon("icons/x.svg", 11., palette.text_muted)),
        )
        .into_any_element()
}

fn render_custom_field(
    name: &str,
    field_editor: &CustomFieldEditor,
    has_saved_value: bool,
    blocked: bool,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let readonly = blocked && !field_editor.is_dirty();
    let def = field_editor.def();
    let can_clear = !def.required
        && (has_saved_value
            || field_editor.is_dirty()
            || match field_editor {
                CustomFieldEditor::Bool { value, .. } => value.is_some(),
                CustomFieldEditor::Enum { value, .. } => value.is_some(),
                CustomFieldEditor::List { items, .. } => !items.is_empty(),
                CustomFieldEditor::Input { .. } | CustomFieldEditor::Text { .. } => false,
            });

    let name_for_clear = name.to_string();
    let weak_clear = weak.clone();
    let header = h_flex()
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
                        .child(name.to_string()),
                )
                .when(def.required, |el| {
                    el.child(
                        div()
                            .text_size(px(11.))
                            .text_color(palette.danger)
                            .child("*"),
                    )
                }),
        )
        .when(can_clear, |el| {
            el.child(
                clickable(
                    div().id(format!("detail-field-clear-{name}")),
                    !blocked,
                    palette.surface_hover,
                    move |window, cx| {
                        let _ = weak_clear.update(cx, |this, cx| {
                            this.clear_detail_custom_field(&name_for_clear, window, cx);
                        });
                    },
                )
                .px(px(4.))
                .py(px(1.))
                .rounded(px(3.))
                .text_size(px(10.))
                .text_color(palette.text_muted)
                .child("Clear"),
            )
        });

    let control: AnyElement = match field_editor {
        CustomFieldEditor::Input {
            input,
            dirty,
            error,
            ..
        } => {
            let name_save = name.to_string();
            let weak_save = weak.clone();
            let can_save = error.is_none();
            v_flex()
                .gap(px(4.))
                .child(
                    Input::new(input)
                        .cleanable(!def.required)
                        .readonly(readonly),
                )
                .when(*dirty, |el| {
                    el.child(h_flex().justify_end().child(mini_button(
                        format!("detail-field-save-{name}"),
                        "Save",
                        can_save,
                        !blocked,
                        palette,
                        move |window, cx| {
                            let _ = weak_save.update(cx, |this, cx| {
                                this.commit_detail_custom_field(&name_save, window, cx);
                            });
                        },
                    )))
                })
                .into_any_element()
        }
        CustomFieldEditor::Text {
            textarea, dirty, ..
        } => {
            let name_save = name.to_string();
            let weak_save = weak.clone();
            v_flex()
                .gap(px(4.))
                .child(Textarea::new(textarea).readonly(readonly).h(px(76.)))
                .when(*dirty, |el| {
                    el.child(h_flex().justify_end().child(mini_button(
                        format!("detail-field-save-{name}"),
                        "Save",
                        true,
                        !blocked,
                        palette,
                        move |window, cx| {
                            let _ = weak_save.update(cx, |this, cx| {
                                this.commit_detail_custom_field(&name_save, window, cx);
                            });
                        },
                    )))
                })
                .into_any_element()
        }
        CustomFieldEditor::Bool { value, .. } => {
            let name_toggle = name.to_string();
            let weak_toggle = weak.clone();
            h_flex()
                .gap(px(8.))
                .items_center()
                .child(
                    Switch::new(format!("detail-field-bool-{name}"))
                        .checked(value.unwrap_or(false))
                        .disabled(blocked)
                        .on_change(move |checked, window, cx| {
                            let val = *checked;
                            let _ = weak_toggle.update(cx, |this, cx| {
                                this.set_detail_bool_field(&name_toggle, val, window, cx);
                            });
                        }),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(if value.is_some() {
                            palette.text_primary
                        } else {
                            palette.text_muted
                        })
                        .child(match value {
                            Some(true) => "true",
                            Some(false) => "false",
                            None => "unset",
                        }),
                )
                .into_any_element()
        }
        CustomFieldEditor::Enum { value, .. } => {
            let name_open = name.to_string();
            let weak_open = weak.clone();
            clickable(
                h_flex().id(format!("detail-field-enum-{name}")),
                !blocked,
                palette.surface_hover,
                move |window, cx| {
                    let _ = weak_open.update(cx, |this, cx| {
                        this.open_detail_enum_picker(&name_open, window, cx);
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
            .bg(palette.surface)
            .child(
                div()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(if value.is_some() {
                        palette.text_primary
                    } else {
                        palette.text_muted
                    })
                    .child(value.clone().unwrap_or_else(|| "Unset".into())),
            )
            .child(svg_icon("icons/chevron-down.svg", 12., palette.text_muted))
            .into_any_element()
        }
        CustomFieldEditor::List {
            items,
            input,
            input_dirty,
            ..
        } => {
            let name_add = name.to_string();
            let weak_add = weak.clone();
            v_flex()
                .gap(px(5.))
                .when(!items.is_empty(), |el| {
                    el.child(h_flex().flex_wrap().gap(px(4.)).children(
                        items.iter().enumerate().map(|(idx, item)| {
                            let name_rm = name.to_string();
                            let item_rm = item.clone();
                            let weak_rm = weak.clone();
                            h_flex()
                                .h(px(20.))
                                .pl(px(6.))
                                .pr(px(3.))
                                .gap(px(3.))
                                .items_center()
                                .rounded(px(4.))
                                .border_1()
                                .border_color(palette.border)
                                .bg(palette.surface_elevated)
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(palette.text_primary)
                                        .child(item.clone()),
                                )
                                .child(
                                    clickable(
                                        div().id(format!("detail-field-{name}-rm-{idx}-{item}")),
                                        !blocked,
                                        palette.surface_hover,
                                        move |window, cx| {
                                            let _ = weak_rm.update(cx, |this, cx| {
                                                this.remove_detail_list_item(
                                                    &name_rm, &item_rm, window, cx,
                                                );
                                            });
                                        },
                                    )
                                    .size(px(14.))
                                    .rounded(px(3.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(svg_icon(
                                        "icons/x.svg",
                                        9.,
                                        palette.text_muted,
                                    )),
                                )
                        }),
                    ))
                })
                .child(Input::new(input).readonly(readonly))
                .when(*input_dirty, |el| {
                    el.child(h_flex().justify_end().child(mini_button(
                        format!("detail-field-add-{name}"),
                        "Add",
                        true,
                        !blocked,
                        palette,
                        move |window, cx| {
                            let _ = weak_add.update(cx, |this, cx| {
                                this.commit_detail_list_field_input(&name_add, window, cx);
                            });
                        },
                    )))
                })
                .into_any_element()
        }
    };

    v_flex()
        .w_full()
        .gap(px(4.))
        .child(header)
        .child(control)
        .when_some(field_editor.error(), |el, err| {
            el.child(
                div()
                    .text_size(px(11.))
                    .text_color(palette.danger)
                    .child(err.to_string()),
            )
        })
        .into_any_element()
}

fn render_metadata_footer(
    task: &Task,
    file_path: &Option<String>,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    v_flex()
        .w_full()
        .px(px(16.))
        .py(px(14.))
        .gap(px(7.))
        .child(section_label("Metadata", palette))
        .child(meta_row("Created", format_timestamp(task.created), palette))
        .child(meta_row("Updated", format_timestamp(task.updated), palette))
        .when_some(task.renumbered_from.as_ref(), |el, old_key| {
            el.child(meta_row("Renumbered from", old_key.to_string(), palette))
        })
        .when_some(file_path.as_ref(), |el, path| {
            let path_copy = path.clone();
            let weak_copy = weak.clone();
            let tooltip: SharedString = format!("Click to copy path:\n{path}").into();
            el.child(
                v_flex()
                    .gap(px(3.))
                    .pt(px(2.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(palette.text_muted)
                            .child("File"),
                    )
                    .child(
                        h_flex()
                            .id("detail-copy-path-btn")
                            .w_full()
                            .px(px(6.))
                            .py(px(4.))
                            .gap(px(6.))
                            .items_center()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(palette.border_subtle)
                            .bg(palette.surface)
                            .cursor_pointer()
                            .tooltip(move |window, cx| {
                                Tooltip::new(tooltip.clone()).build(window, cx)
                            })
                            .hover(|s| s.bg(palette.surface_hover))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(path_copy.clone()));
                                let _ = weak_copy.update(cx, |this, cx| {
                                    this.show_notice("Copied file path", false, cx);
                                });
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(palette.mono_font)
                                    .text_size(px(10.))
                                    .text_color(palette.text_secondary)
                                    .child(path.clone()),
                            )
                            .child(svg_icon("icons/copy.svg", 10., palette.text_muted)),
                    ),
            )
        })
        .into_any_element()
}

fn meta_row(label: &'static str, value: String, palette: &CadetPalette) -> AnyElement {
    h_flex()
        .w_full()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(11.))
                .text_color(palette.text_muted)
                .child(label),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_family(palette.mono_font)
                .text_size(px(11.))
                .text_color(palette.text_secondary)
                .child(value),
        )
        .into_any_element()
}

pub fn open_prerequisite_picker(
    ctx: TriageContext,
    title: String,
    candidates: Vec<TaskRow>,
    on_pick: impl Fn(String, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let close_slot: CloseSlot = Rc::new(RefCell::new(None));
    let reg_for_focus = ctx.registry.clone();
    let view = cx.new(|cx| {
        PrerequisitePickerView::new(
            candidates,
            ctx.palette,
            reg_for_focus,
            Rc::clone(&close_slot),
            Rc::new(on_pick),
            window,
            cx,
        )
    });
    let focus_input = view.read(cx).input.clone();
    let render_view = view.clone();

    let (_, close_fn) = open_owned_dialog(
        ctx.registry,
        OwnedDialogSpec {
            title,
            width: 420.,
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
}

type PickStringFn = Rc<dyn Fn(String, &mut Window, &mut App)>;

struct PrerequisitePickerView {
    input: Entity<InputState>,
    candidates: Vec<TaskRow>,
    selected: usize,
    query: String,
    palette: CadetPalette,
    close: CloseSlot,
    on_pick: PickStringFn,
    _subscriptions: Vec<Subscription>,
}

impl PrerequisitePickerView {
    fn new(
        candidates: Vec<TaskRow>,
        palette: CadetPalette,
        registry: Entity<GpuiShortcutRegistry>,
        close: CloseSlot,
        on_pick: PickStringFn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Filter by key or title, or enter KEY / project/KEY…")
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Focus => {
                    let window_id = window.window_handle().window_id();
                    registry.update(cx, |reg, _| reg.interrupt(window_id));
                }
                InputEvent::Change => {
                    this.query = state.read(cx).value().to_string();
                    this.selected = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    this.confirm_selected(window, cx);
                }
                InputEvent::Blur => {}
            },
        );
        Self {
            input,
            candidates,
            selected: 0,
            query: String::new(),
            palette,
            close,
            on_pick,
            _subscriptions: vec![sub],
        }
    }

    fn filtered(&self) -> Vec<&TaskRow> {
        let q = self.query.trim().to_lowercase();
        if q.is_empty() {
            return self.candidates.iter().collect();
        }
        let mut matches: Vec<_> = self
            .candidates
            .iter()
            .filter(|row| {
                row.summary.key.to_string().to_lowercase().contains(&q)
                    || row.summary.title.to_lowercase().contains(&q)
                    || row.summary.state.to_lowercase().contains(&q)
            })
            .collect();
        matches.sort_by_key(|row| !row.summary.key.to_string().eq_ignore_ascii_case(&q));
        matches
    }

    fn foreign_key_input(&self) -> Option<String> {
        let raw = self.query.trim();
        if raw.is_empty() {
            return None;
        }
        let is_own_key = self
            .candidates
            .iter()
            .any(|row| row.summary.key.to_string().eq_ignore_ascii_case(raw));
        if is_own_key {
            return None;
        }
        let valid = cadet_core::TaskKey::parse(raw).is_some()
            || raw.rsplit_once('/').is_some_and(|(p, k)| {
                !p.trim().is_empty() && cadet_core::TaskKey::parse(k.trim()).is_some()
            });
        valid.then(|| raw.to_string())
    }

    fn options(&self) -> Vec<PickerOption> {
        let mut opts = Vec::new();
        if let Some(foreign) = self.foreign_key_input() {
            opts.push(PickerOption::Foreign(foreign));
        }
        for row in self.filtered() {
            opts.push(PickerOption::Local(Box::new(row.clone())));
        }
        opts
    }

    fn confirm_selected(&self, window: &mut Window, cx: &mut Context<Self>) {
        let options = self.options();
        let Some(opt) = options.get(self.selected) else {
            return;
        };
        let target = match opt {
            PickerOption::Foreign(k) => k.clone(),
            PickerOption::Local(row) => row.summary.uid.clone(),
        };
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
        (self.on_pick)(target, window, cx);
    }

    fn confirm_uid(&self, target_uid: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
        (self.on_pick)(target_uid, window, cx);
    }

    fn cancel(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
    }
}

#[derive(Clone)]
enum PickerOption {
    Foreign(String),
    Local(Box<TaskRow>),
}

impl Render for PrerequisitePickerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let options = self.options();
        let len = options.len();
        let weak_down = cx.weak_entity();
        let weak_up = cx.weak_entity();
        let weak_keys = cx.weak_entity();

        v_flex()
            .id("detail-prereq-picker")
            .w_full()
            .p(px(12.))
            .gap(px(8.))
            .capture_action::<MoveDown>(move |_, _, cx| {
                let _ = weak_down.update(cx, |this, cx| {
                    let count = this.options().len();
                    if count > 0 {
                        this.selected = (this.selected + 1).min(count - 1);
                        cx.notify();
                    }
                });
                cx.stop_propagation();
            })
            .capture_action::<MoveUp>(move |_, _, cx| {
                let _ = weak_up.update(cx, |this, cx| {
                    this.selected = this.selected.saturating_sub(1);
                    cx.notify();
                });
                cx.stop_propagation();
            })
            .on_key_down(move |event, window, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    let _ = weak_keys.update(cx, |this, cx| {
                        this.cancel(window, cx);
                    });
                    cx.stop_propagation();
                }
            })
            .child(Input::new(&self.input).cleanable(true).prefix(svg_icon(
                "icons/search.svg",
                13.,
                palette.text_muted,
            )))
            .child(
                v_flex()
                    .id("prereq-picker-scroll")
                    .max_h(px(260.))
                    .overflow_y_scroll()
                    .gap(px(2.))
                    .when(len == 0, |el| {
                        el.child(
                            div()
                                .py(px(12.))
                                .text_size(px(12.))
                                .text_color(palette.text_muted)
                                .child("No matching tasks available."),
                        )
                    })
                    .children(options.into_iter().enumerate().map(|(idx, opt)| {
                        let is_selected = idx == self.selected;
                        let weak_click = cx.weak_entity();
                        match opt {
                            PickerOption::Foreign(foreign_key) => {
                                let target = foreign_key.clone();
                                h_flex()
                                    .id("prereq-opt-foreign")
                                    .h(px(32.))
                                    .w_full()
                                    .px(px(8.))
                                    .gap(px(8.))
                                    .items_center()
                                    .rounded(px(5.))
                                    .cursor_pointer()
                                    .bg(if is_selected {
                                        palette.surface_selected
                                    } else {
                                        palette.surface_elevated
                                    })
                                    .hover(|s| s.bg(palette.surface_hover))
                                    .on_click(move |_, window, cx| {
                                        let _ = weak_click.update(cx, |this, cx| {
                                            this.confirm_uid(target.clone(), window, cx);
                                        });
                                    })
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(palette.mono_font)
                                            .text_size(px(11.))
                                            .text_color(palette.text_secondary)
                                            .child(format!("Add {foreign_key}")),
                                    )
                            }
                            PickerOption::Local(row) => {
                                let target_uid = row.summary.uid.clone();
                                let key_str =
                                    crate::task_changes::task_number_label(&row.summary.key);
                                h_flex()
                                    .id(if row.summary.key.number == 0 {
                                        format!("prereq-opt-{}", row.summary.uid)
                                    } else {
                                        format!("prereq-opt-{key_str}")
                                    })
                                    .h(px(32.))
                                    .w_full()
                                    .px(px(8.))
                                    .gap(px(8.))
                                    .items_center()
                                    .rounded(px(5.))
                                    .cursor_pointer()
                                    .bg(if is_selected {
                                        palette.surface_selected
                                    } else {
                                        palette.surface_elevated
                                    })
                                    .hover(|s| s.bg(palette.surface_hover))
                                    .on_click(move |_, window, cx| {
                                        let _ = weak_click.update(cx, |this, cx| {
                                            this.confirm_uid(target_uid.clone(), window, cx);
                                        });
                                    })
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(palette.mono_font)
                                            .text_size(px(11.))
                                            .text_color(palette.text_secondary)
                                            .child(key_str),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(12.))
                                            .text_color(palette.text_primary)
                                            .child(row.summary.title),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(11.))
                                            .text_color(palette.text_muted)
                                            .child(row.summary.state),
                                    )
                            }
                        }
                    })),
            )
    }
}

pub fn open_enum_picker(
    ctx: TriageContext,
    field_name: String,
    current: Option<String>,
    options: Vec<String>,
    on_pick: impl Fn(String, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let close_slot: CloseSlot = Rc::new(RefCell::new(None));
    let view = cx.new(|cx| {
        EnumPickerView::new(
            current,
            options,
            ctx.palette,
            Rc::clone(&close_slot),
            Rc::new(on_pick),
            cx,
        )
    });
    let focus_view = view.clone();
    let render_view = view.clone();
    let title = format!("Set {field_name}");
    let (_, close_fn) = open_owned_dialog(
        ctx.registry,
        OwnedDialogSpec {
            title,
            width: 340.,
            initial_focus: Rc::new(move |window, cx| focus_view.focus_handle(cx).focus(window, cx)),
            body: Rc::new(move |_, _| div().w_full().child(render_view.clone()).into_any_element()),
            on_dismiss: None,
        },
        window,
        cx,
    );
    *close_slot.borrow_mut() = Some(close_fn);
}

struct EnumPickerView {
    current: Option<String>,
    options: Vec<String>,
    selected: usize,
    palette: CadetPalette,
    close: CloseSlot,
    on_pick: PickStringFn,
    focus_handle: FocusHandle,
}

impl EnumPickerView {
    fn new(
        current: Option<String>,
        options: Vec<String>,
        palette: CadetPalette,
        close: CloseSlot,
        on_pick: PickStringFn,
        cx: &mut Context<Self>,
    ) -> Self {
        let selected = current
            .as_deref()
            .and_then(|c| options.iter().position(|o| o == c))
            .unwrap_or(0);
        Self {
            current,
            options,
            selected,
            palette,
            close,
            on_pick,
            focus_handle: cx.focus_handle(),
        }
    }

    fn confirm(&self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(choice) = self.options.get(idx).cloned() else {
            return;
        };
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
        (self.on_pick)(choice, window, cx);
    }

    fn cancel(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(close) = self.close.borrow().clone() {
            close(window, cx);
        }
    }
}

impl Focusable for EnumPickerView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for EnumPickerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let weak = cx.weak_entity();
        v_flex()
            .id("detail-enum-picker")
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
                        if !this.options.is_empty() {
                            this.selected = (this.selected + 1).min(this.options.len() - 1);
                            cx.notify();
                        }
                        cx.stop_propagation();
                    }
                    "k" | "up" => {
                        this.selected = this.selected.saturating_sub(1);
                        cx.notify();
                        cx.stop_propagation();
                    }
                    "enter" => {
                        this.confirm(this.selected, window, cx);
                        cx.stop_propagation();
                    }
                    "escape" => {
                        this.cancel(window, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                });
            })
            .children(self.options.iter().enumerate().map(|(idx, option)| {
                let is_selected = idx == self.selected;
                let is_current = self.current.as_deref() == Some(option.as_str());
                let weak_click = cx.weak_entity();
                h_flex()
                    .id(format!("enum-opt-{idx}-{option}"))
                    .h(px(30.))
                    .w_full()
                    .px(px(10.))
                    .items_center()
                    .justify_between()
                    .rounded(px(5.))
                    .cursor_pointer()
                    .bg(if is_selected {
                        palette.surface_selected
                    } else {
                        palette.surface_elevated
                    })
                    .hover(|s| s.bg(palette.surface_hover))
                    .on_click(move |_, window, cx| {
                        let _ = weak_click.update(cx, |this, cx| {
                            this.confirm(idx, window, cx);
                        });
                    })
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(if is_selected {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(palette.text_primary)
                            .child(option.clone()),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn field(ty: FieldType, required: bool) -> FieldDef {
        FieldDef {
            name: "f".into(),
            ty,
            required,
        }
    }

    #[test]
    fn validates_all_custom_field_types_including_datetime_with_jiff_timestamp() {
        assert_eq!(
            parse_field_input(&field(FieldType::Str, false), "   ").unwrap(),
            None
        );
        assert!(parse_field_input(&field(FieldType::Str, true), "").is_err());
        assert_eq!(
            parse_field_input(&field(FieldType::Text, false), "   \n  ").unwrap(),
            None
        );
        assert!(parse_field_input(&field(FieldType::Text, true), "  \t ").is_err());
        assert_eq!(
            parse_field_input(&field(FieldType::Text, false), "line 1\nline 2").unwrap(),
            Some(FieldValue::Str("line 1\nline 2".into()))
        );
        assert_eq!(
            parse_field_input(&field(FieldType::Int, false), "42").unwrap(),
            Some(FieldValue::Int(42))
        );
        assert!(parse_field_input(&field(FieldType::Int, false), "3.14").is_err());
        assert_eq!(
            parse_field_input(&field(FieldType::Float, false), "2.5").unwrap(),
            Some(FieldValue::Float(2.5))
        );
        assert!(parse_field_input(&field(FieldType::Float, false), "NaN").is_err());
        assert_eq!(
            parse_field_input(&field(FieldType::Bool, false), "true").unwrap(),
            Some(FieldValue::Bool(true))
        );
        assert_eq!(
            parse_field_input(&field(FieldType::Bool, false), "0").unwrap(),
            Some(FieldValue::Bool(false))
        );
        assert!(parse_field_input(&field(FieldType::Bool, false), "maybe").is_err());
        assert_eq!(
            parse_field_input(&field(FieldType::Date, false), "2026-08-10").unwrap(),
            Some(FieldValue::Date("2026-08-10".into()))
        );
        assert!(parse_field_input(&field(FieldType::Date, false), "2026-13-01").is_err());
        assert_eq!(
            parse_field_input(&field(FieldType::DateTime, false), "2026-08-10T14:30:00Z").unwrap(),
            Some(FieldValue::Date("2026-08-10T14:30:00Z".into()))
        );
        assert!(parse_field_input(&field(FieldType::DateTime, false), "2026-08-10").is_err());
        assert!(parse_field_input(&field(FieldType::DateTime, false), "not-a-timestamp").is_err());
        assert_eq!(
            parse_field_input(
                &field(FieldType::Enum(vec!["a".into(), "b".into()]), false),
                "a"
            )
            .unwrap(),
            Some(FieldValue::Str("a".into()))
        );
        assert!(
            parse_field_input(
                &field(FieldType::Enum(vec!["a".into(), "b".into()]), false),
                "c"
            )
            .is_err()
        );
        assert_eq!(
            parse_field_input(&field(FieldType::ListStr, false), "alpha, beta, alpha, ").unwrap(),
            Some(FieldValue::List(vec!["alpha".into(), "beta".into()]))
        );
    }

    #[gpui::test]
    fn foreign_key_is_offered_first_even_when_own_title_matches(cx: &mut gpui::TestAppContext) {
        let candidates = vec![TaskRow {
            progress: None,
            project_id: "md".into(),
            project_name: "Markdown".into(),
            project_prefix: "MD".into(),
            backend: cadet_registry::BackendKind::Markdown,
            summary: cadet_store_sqlite::TaskSummary {
                uid: cadet_core::TaskUid::generate().as_str().to_string(),
                key: cadet_core::TaskKey::new("MD", 1),
                title: "Wait for CADET-4".into(),
                state: "todo".into(),
                due: None,
                priority: cadet_core::Priority::Normal,
                tags: Vec::new(),
                depends_on: Vec::new(),
                parent: None,
                fields: BTreeMap::new(),
                updated: None,
            },
            waits: Vec::new(),
            is_eligible: true,
            eligibility_unknown: false,
            is_terminal: false,
            is_overdue: false,
            is_due_today: false,
        }];
        let dir = tempfile::TempDir::new().unwrap();
        cx.update(|cx| {
            let reg = crate::shortcuts::build_shortcut_registry(dir.path(), false, cx).registry;
            let window = cx.open_window(Default::default(), move |window, cx| {
                let palette = crate::theme::CadetPalette::dark();
                cx.new(|cx| {
                    let mut view = PrerequisitePickerView::new(
                        candidates.clone(),
                        palette,
                        reg,
                        Rc::new(RefCell::new(None)),
                        Rc::new(|_, _, _| {}),
                        window,
                        cx,
                    );
                    view.query = "CADET-4".into();
                    let opts = view.options();
                    assert_eq!(opts.len(), 2);
                    assert!(matches!(&opts[0], PickerOption::Foreign(k) if k == "CADET-4"));
                    assert!(matches!(&opts[1], PickerOption::Local(r) if r.summary.key.to_string() == "MD-1"));
                    view
                })
            });
            std::mem::drop(window);
        });
    }
}
