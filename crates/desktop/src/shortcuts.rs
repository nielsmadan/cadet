use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use cadet_app::{CompletionTarget, render_field_value, resolve_completion_target};
use cadet_core::{Capability, Priorities, Priority, ProjectConfig, SourceCapabilities};
use cadet_registry::BackendKind;
use gpui::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, EntityId,
    InteractiveElement as _, IntoElement, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled as _, Subscription, TitlebarOptions, WeakEntity,
    Window, WindowBounds, WindowId, WindowOptions, div, prelude::FluentBuilder as _, px, size,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::dialog::DialogId;
use gpui_component::tab::{Tab, TabBar};
use gpui_component::{
    ActiveTheme as _, Root, Selectable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_shortcutkit::action::{ActionRef, BindingId, ShortcutAction};
use gpui_shortcutkit::core::define_actions;
use gpui_shortcutkit::core_registry::{RegistryError, ShortcutRegistry};
use gpui_shortcutkit::headless::{Command, CommandId, FuzzyFilter};
use gpui_shortcutkit::persistence::{FileStore, ShortcutReloadResult, ShortcutSaveResult};
use gpui_shortcutkit::shortcut::Platform;
use gpui_shortcutkit::{
    ActiveContextGuard, CommandPalette, CommandPaletteAppearance, CommandPaletteSize,
    CommandPaletteView, CommandProvider, CommandShortcutStyle, ContextLayout, FocusGateConfig,
    GlobalBindingStatus, GlobalFailureReason, GpuiCommand, GpuiCommandAction, GpuiShortcutRegistry,
    HintHUDOptions, KeyBindingsLegendView, KeyBindingsPresentation, KeyBindingsStyle,
    LegendColumns, LegendOptions, LegendSize, LegendStyle, RegistryEvent, ShortcutHintPresenter,
    ShortcutHost, ShortcutPreferencesView, SystemGlobalActivator, WindowKeyboardOwnership,
    context::ContextSpec, init_registry, is_standard_text_editing_shortcut, is_text_input_focused,
    keystroke_to_shortcut, keystroke_to_step, open_command_palette_sheet,
};

use crate::prefs::{DesktopPrefs, ThemeMode};
use crate::remote::RemoteProblem;
use crate::service::{TaskDetailData, TaskRef, TaskRow, project_display_name};
use crate::state::{AppModel, Route, SmartView, allowed_transitions};
use crate::theme::CadetPalette;
use crate::views::list_settings::{ListChangeHandler, ListSettings, ListSettingsView};
use crate::views::sources::{SourceActions, SourceList, SourcesView};

pub const CTX_APP: &str = "cadet.app";
pub const CTX_LIST: &str = "cadet.list";
pub const CTX_DETAIL: &str = "cadet.detail";
pub const CTX_GLOBAL: &str = "cadet.global";

pub const SHORTCUTS_FILE: &str = "desktop-shortcuts.toml";
pub const COMMAND_SOURCE_ID: &str = "cadet.commands";
pub const MAX_TASK_COMMANDS: usize = 50;

define_actions! {
    pub enum AppAction {
        CommandPalette {
            id: "command_palette",
            display_name: "Command Palette…",
            defaults: ["cmd+k"],
            allows_key_repeat: false,
            include_in_palette: false,
        },
        FocusSearch {
            id: "focus_search",
            display_name: "Search Tasks",
            defaults: ["/"],
        },
        NewTask {
            id: "new_task",
            display_name: "New Task…",
            defaults: ["c"],
        },
        Refresh {
            id: "refresh",
            display_name: "Refresh",
            defaults: ["cmd+r"],
        },
        ToggleSidebar {
            id: "toggle_sidebar",
            display_name: "Toggle Sidebar",
            defaults: ["cmd+\\"],
        },
        Undo {
            id: "undo",
            display_name: "Undo Project Change",
            defaults: ["cmd+z"],
            allows_key_repeat: false,
        },
        CycleTheme {
            id: "cycle_theme",
            display_name: "Cycle Theme",
            defaults: ["cmd+shift+l"],
        },
        ShowLegend {
            id: "show_legend",
            display_name: "Show Keyboard Shortcuts",
            defaults: ["shift+/"],
        },
        OpenPreferences {
            id: "open_preferences",
            display_name: "Preferences…",
            defaults: ["cmd+,"],
        },
        GoActive {
            id: "go_active",
            display_name: "Go to Active",
            defaults: ["g, a"],
        },
        GoEligible {
            id: "go_eligible",
            display_name: "Go to Eligible",
            defaults: ["g, e"],
        },
        GoOverdue {
            id: "go_overdue",
            display_name: "Go to Overdue",
            defaults: ["g, o"],
        },
        GoAll {
            id: "go_all",
            display_name: "Go to All Tasks",
            defaults: ["g, l"],
        },
        GoProject1 {
            id: "go_project_1",
            display_name: "Go to Project 1",
            defaults: ["g, 1"],
        },
        GoProject2 {
            id: "go_project_2",
            display_name: "Go to Project 2",
            defaults: ["g, 2"],
        },
        GoProject3 {
            id: "go_project_3",
            display_name: "Go to Project 3",
            defaults: ["g, 3"],
        },
        GoProject4 {
            id: "go_project_4",
            display_name: "Go to Project 4",
            defaults: ["g, 4"],
        },
        GoProject5 {
            id: "go_project_5",
            display_name: "Go to Project 5",
            defaults: ["g, 5"],
        },
        GoProject6 {
            id: "go_project_6",
            display_name: "Go to Project 6",
            defaults: ["g, 6"],
        },
        GoProject7 {
            id: "go_project_7",
            display_name: "Go to Project 7",
            defaults: ["g, 7"],
        },
        GoProject8 {
            id: "go_project_8",
            display_name: "Go to Project 8",
            defaults: ["g, 8"],
        },
        GoProject9 {
            id: "go_project_9",
            display_name: "Go to Project 9",
            defaults: ["g, 9"],
        },
    }
}

impl AppAction {
    pub fn project_index(self) -> Option<usize> {
        match self {
            AppAction::GoProject1 => Some(0),
            AppAction::GoProject2 => Some(1),
            AppAction::GoProject3 => Some(2),
            AppAction::GoProject4 => Some(3),
            AppAction::GoProject5 => Some(4),
            AppAction::GoProject6 => Some(5),
            AppAction::GoProject7 => Some(6),
            AppAction::GoProject8 => Some(7),
            AppAction::GoProject9 => Some(8),
            _ => None,
        }
    }
}

define_actions! {
    pub enum ListAction {
        NextTask {
            id: "next_task",
            display_name: "Next Task",
            defaults: ["j", "down"],
        },
        PrevTask {
            id: "prev_task",
            display_name: "Previous Task",
            defaults: ["k", "up"],
        },
        OpenDetail {
            id: "open_detail",
            display_name: "Open Task Detail",
            defaults: ["enter", "o"],
        },
        SetState {
            id: "set_state",
            display_name: "Set State",
            defaults: ["s"],
            allows_key_repeat: false,
        },
        SetPriority {
            id: "set_priority",
            display_name: "Set Priority",
            defaults: ["p"],
            allows_key_repeat: false,
        },
        SetDue {
            id: "set_due",
            display_name: "Set Due Date",
            defaults: ["d"],
            allows_key_repeat: false,
        },
        EditTags {
            id: "edit_tags",
            display_name: "Edit Tags",
            defaults: ["t"],
            allows_key_repeat: false,
        },
        MarkDone {
            id: "mark_done",
            display_name: "Mark Done",
            defaults: ["x"],
            allows_key_repeat: false,
        },
        DeleteTask {
            id: "delete_task",
            display_name: "Delete Task",
            defaults: ["shift+cmd+backspace"],
            allows_key_repeat: false,
        },
    }
}

impl ListAction {
    pub fn changes_task(self) -> bool {
        match self {
            Self::NextTask | Self::PrevTask | Self::OpenDetail => false,
            Self::SetState
            | Self::SetPriority
            | Self::SetDue
            | Self::EditTags
            | Self::MarkDone
            | Self::DeleteTask => true,
        }
    }
}

define_actions! {
    pub enum DetailAction {
        BackToList {
            id: "back_to_list",
            display_name: "Back to List",
            defaults: ["escape"],
        },
        SetState {
            id: "set_state",
            display_name: "Set State",
            defaults: ["s"],
            allows_key_repeat: false,
        },
        SetPriority {
            id: "set_priority",
            display_name: "Set Priority",
            defaults: ["p"],
            allows_key_repeat: false,
        },
        SetDue {
            id: "set_due",
            display_name: "Set Due Date",
            defaults: ["d"],
            allows_key_repeat: false,
        },
        EditTags {
            id: "edit_tags",
            display_name: "Edit Tags",
            defaults: ["t"],
            allows_key_repeat: false,
        },
        ToggleBodyEdit {
            id: "toggle_body_edit",
            display_name: "Edit / Preview Body",
            defaults: ["e"],
        },
        OpenExternalEditor {
            id: "open_external_editor",
            display_name: "Open in External Editor",
            defaults: ["cmd+shift+e"],
        },
        MarkDone {
            id: "mark_done",
            display_name: "Mark Done",
            defaults: ["x"],
            allows_key_repeat: false,
        },
        DeleteTask {
            id: "delete_task",
            display_name: "Delete Task",
            defaults: ["shift+cmd+backspace"],
            allows_key_repeat: false,
        },
    }
}

define_actions! {
    pub enum GlobalAction {
        QuickCapture {
            id: "quick_capture",
            display_name: "Quick Capture Task",
            defaults: [],
            include_in_palette: false,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowCommand {
    App(AppAction),
    List(ListAction),
    Detail(DetailAction),
    Global(GlobalAction),
    OpenSmartView(SmartView),
    OpenProject(String),
    OpenTask(TaskRef),
    AdoptPending(String),
    UndoProject(String),
    MoveTaskState {
        task: TaskRef,
        state: String,
    },
    SetTaskPriority {
        task: TaskRef,
        seen: Vec<Priority>,
        priority: Priority,
    },
    MarkTaskDone(TaskRef),
    DeleteTask(TaskRef),
    OpenExternalEditor(TaskRef),
    SetThemeMode(ThemeMode),
    AddSource,
    RefreshSource(String),
    EditSource(String),
}

pub type CommandHandler = Rc<dyn Fn(WindowCommand, Option<&mut Window>, &mut App)>;
pub type CommandSourceFn = Rc<dyn Fn(&str, &App) -> CommandContext>;
pub type PersistenceNoticeHandler = Rc<dyn Fn(Option<String>, &mut App)>;

#[derive(Debug, Clone)]
pub struct CommandProjectInfo {
    pub id: String,
    pub name: String,
    pub prefix: String,
    pub backend: BackendKind,
    pub pending_adoption: usize,
    pub can_undo: bool,
}

#[derive(Debug, Clone)]
pub struct CommandTaskInfo {
    pub task_ref: TaskRef,
    pub project_name: String,
    pub project_prefix: String,
    pub title: String,
    pub state: String,
    pub priority: Priority,
    pub tags: Vec<String>,
    pub field_values: Vec<String>,
    pub is_terminal: bool,
    pub has_markdown_file: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FocusCompletionTarget {
    Resolved(String),
    Choose(Vec<String>),
    NoneConfigured,
}

#[derive(Debug, Clone)]
pub struct CommandFocusTask {
    pub info: CommandTaskInfo,
    pub allowed_transitions: Vec<String>,
    pub completion_target: FocusCompletionTarget,
    pub priorities: Priorities,
    pub seen_priorities: Vec<Priority>,
    pub capabilities: SourceCapabilities,
}

#[derive(Debug, Clone, Default)]
pub struct CommandContext {
    pub projects: Vec<CommandProjectInfo>,
    pub sources: Vec<String>,
    pub tasks: Vec<CommandTaskInfo>,
    pub focused_task: Option<CommandFocusTask>,
    pub undo_target_project: Option<String>,
    pub theme_mode: ThemeMode,
}

impl CommandContext {
    pub fn from_model(model: &AppModel, query: &str) -> Self {
        let trimmed_query = query.trim();
        let projects: Vec<CommandProjectInfo> = model
            .snapshot
            .projects
            .iter()
            .map(|proj| {
                let prefix = proj
                    .prefix()
                    .map(str::to_string)
                    .unwrap_or_else(|| proj.project.id.to_ascii_uppercase());
                CommandProjectInfo {
                    id: proj.project.id.clone(),
                    name: proj.display_name(),
                    prefix,
                    backend: proj.project.backend,
                    pending_adoption: proj.pending_adoption,
                    can_undo: proj.can_undo && model.undo_block(&proj.project.id).is_none(),
                }
            })
            .collect();

        let tasks = if trimmed_query.is_empty() {
            model
                .snapshot
                .projects
                .iter()
                .flat_map(|proj| proj.tasks.iter())
                .take(MAX_TASK_COMMANDS)
                .map(task_info_from_row)
                .collect()
        } else {
            let pattern = FuzzyFilter::parse_pattern(trimmed_query);
            let mut fuzzy = FuzzyFilter::new();
            let mut scored: Vec<(u32, usize, CommandTaskInfo)> = model
                .projects()
                .flat_map(|proj| proj.tasks.iter())
                .enumerate()
                .filter_map(|(idx, row)| {
                    let info = task_info_from_row(row);
                    let key = if info.task_ref.key.number > 0 {
                        info.task_ref.key.to_string()
                    } else {
                        String::new()
                    };
                    let display_name = if key.is_empty() {
                        info.title.clone()
                    } else {
                        format!("{key} · {}", info.title)
                    };
                    let subtitle = format!("{} · {}", info.project_name, info.state);
                    let mut best = fuzzy.score_pattern(&pattern, &display_name);
                    best = max_score(best, fuzzy.score_pattern(&pattern, &subtitle));
                    for field in [
                        key.as_str(),
                        info.task_ref.project_id.as_str(),
                        info.project_name.as_str(),
                        info.project_prefix.as_str(),
                        info.state.as_str(),
                    ] {
                        best = max_score(best, fuzzy.score_pattern(&pattern, field));
                    }
                    for tag in &info.tags {
                        best = max_score(best, fuzzy.score_pattern(&pattern, tag));
                    }
                    for value in &info.field_values {
                        best = max_score(best, fuzzy.score_pattern(&pattern, value));
                    }
                    best.map(|score| (score, idx, info))
                })
                .collect();
            scored.sort_by_key(|(score, idx, _)| (Reverse(*score), *idx));
            scored.truncate(MAX_TASK_COMMANDS);
            scored.into_iter().map(|(_, _, info)| info).collect()
        };

        let focused_task = match &model.route {
            Route::Detail(task_ref) => model
                .active_detail
                .as_ref()
                .filter(|detail| {
                    detail.project.id == task_ref.project_id
                        && detail.task.uid.as_str() == task_ref.uid
                })
                .map(|detail| focus_task_from_detail(model, detail))
                .or_else(|| {
                    model
                        .detail_row(task_ref)
                        .and_then(|row| focus_task_from_row(model, &row))
                }),
            Route::List => model
                .selected_row()
                .and_then(|row| focus_task_from_row(model, &row)),
        };

        Self {
            projects,
            sources: model
                .sources
                .iter()
                .map(|state| state.source.name.clone())
                .collect(),
            tasks,
            focused_task,
            undo_target_project: model.undo_target_project(),
            theme_mode: model.theme_mode,
        }
    }
}

fn max_score(current: Option<u32>, candidate: Option<u32>) -> Option<u32> {
    match (current, candidate) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn task_info_from_row(row: &TaskRow) -> CommandTaskInfo {
    CommandTaskInfo {
        task_ref: AppModel::task_ref(row),
        project_name: row.project_name.clone(),
        project_prefix: row.project_prefix.clone(),
        title: row.summary.title.clone(),
        state: row.summary.state.clone(),
        priority: row.summary.priority.clone(),
        tags: row.summary.tags.clone(),
        field_values: row
            .summary
            .fields
            .values()
            .map(render_field_value)
            .collect(),
        is_terminal: row.is_terminal,
        has_markdown_file: row.backend == BackendKind::Markdown,
    }
}

fn focus_task_from_row(model: &AppModel, row: &TaskRow) -> Option<CommandFocusTask> {
    let cfg = model.project_snapshot(&row.project_id)?.config.as_ref();
    Some(focus_task(model, task_info_from_row(row), cfg))
}

fn focus_task_from_detail(model: &AppModel, detail: &TaskDetailData) -> CommandFocusTask {
    let info = CommandTaskInfo {
        task_ref: TaskRef {
            project_id: detail.project.id.clone(),
            uid: detail.task.uid.as_str().to_string(),
            key: detail.task.key.clone(),
        },
        project_name: project_display_name(&detail.project, Some(&detail.config)),
        project_prefix: detail.config.prefix.clone(),
        title: detail.task.title.clone(),
        state: detail.task.state.clone(),
        priority: detail.task.priority.clone(),
        tags: detail.task.tags.clone(),
        field_values: detail
            .task
            .fields
            .values()
            .map(render_field_value)
            .collect(),
        is_terminal: detail.config.workflow.terminal.contains(&detail.task.state),
        has_markdown_file: detail.project.backend == BackendKind::Markdown
            && detail.file_path.is_some(),
    };
    focus_task(model, info, Some(&detail.config))
}

fn focus_task(
    model: &AppModel,
    info: CommandTaskInfo,
    cfg: Option<&ProjectConfig>,
) -> CommandFocusTask {
    let (allowed, completion_target, priorities) = match cfg {
        Some(cfg) => (
            allowed_transitions(cfg, &info.state),
            match resolve_completion_target(cfg) {
                CompletionTarget::Resolved(state) => {
                    FocusCompletionTarget::Resolved(state.to_string())
                }
                CompletionTarget::Choose(states) => {
                    FocusCompletionTarget::Choose(states.into_iter().map(str::to_string).collect())
                }
                CompletionTarget::NoneConfigured => FocusCompletionTarget::NoneConfigured,
            },
            cfg.priorities.clone(),
        ),
        None => (
            Vec::new(),
            FocusCompletionTarget::NoneConfigured,
            Priorities::default(),
        ),
    };
    CommandFocusTask {
        seen_priorities: model.seen_priorities(&info.task_ref, &info.priority),
        capabilities: model.project_capabilities(&info.task_ref.project_id),
        info,
        allowed_transitions: allowed,
        completion_target,
        priorities,
    }
}

struct ProviderState {
    source: Option<CommandSourceFn>,
    handler: Option<CommandHandler>,
}

#[derive(Clone)]
pub struct CadetCommandProvider {
    state: Rc<RefCell<ProviderState>>,
}

impl CadetCommandProvider {
    pub fn new() -> Self {
        Self {
            state: Rc::new(RefCell::new(ProviderState {
                source: None,
                handler: None,
            })),
        }
    }

    pub fn set_source(&self, source: CommandSourceFn) {
        self.state.borrow_mut().source = Some(source);
    }

    pub fn set_handler(&self, handler: CommandHandler) {
        self.state.borrow_mut().handler = Some(handler);
    }
}

impl Default for CadetCommandProvider {
    fn default() -> Self {
        Self::new()
    }
}

fn make_command(
    command_id: String,
    display_name: String,
    subtitle: Option<String>,
    keywords: Vec<String>,
    handler: Option<CommandHandler>,
    cmd: WindowCommand,
) -> GpuiCommand {
    Command {
        id: CommandId::Custom {
            source_id: COMMAND_SOURCE_ID.to_string(),
            command_id,
        },
        display_name,
        subtitle,
        keywords,
        shortcut: None,
        execute: GpuiCommandAction::custom(move |window, cx| {
            if let Some(handler) = &handler {
                handler(cmd.clone(), Some(window), cx);
            }
        }),
    }
}

impl CommandProvider for CadetCommandProvider {
    fn commands(&self, query: &str, cx: &App) -> Vec<GpuiCommand> {
        let (source, handler) = {
            let inner = self.state.borrow();
            (inner.source.clone(), inner.handler.clone())
        };
        let Some(source) = source else {
            return Vec::new();
        };
        let ctx = source(query, cx);
        let mut commands = Vec::new();

        for view in [
            SmartView::Active,
            SmartView::Eligible,
            SmartView::Overdue,
            SmartView::All,
        ] {
            commands.push(make_command(
                format!("smart:{}", view.key()),
                format!("View: {}", view.label()),
                Some("Smart View".to_string()),
                vec!["view".into(), "smart".into(), view.key().into()],
                handler.clone(),
                WindowCommand::OpenSmartView(view),
            ));
        }

        for proj in &ctx.projects {
            commands.push(make_command(
                format!("project:{}", proj.id),
                format!("Project: {}", proj.name),
                Some(format!("{} · {}", proj.id, proj.prefix)),
                vec![
                    "project".into(),
                    proj.id.clone(),
                    proj.prefix.clone(),
                    proj.backend.as_str().into(),
                ],
                handler.clone(),
                WindowCommand::OpenProject(proj.id.clone()),
            ));

            if proj.backend == BackendKind::Markdown && proj.pending_adoption > 0 {
                commands.push(make_command(
                    format!("adopt:{}", proj.id),
                    format!("Adopt {} Pending in {}", proj.pending_adoption, proj.name),
                    Some(proj.id.clone()),
                    vec!["adopt".into(), "pending".into(), proj.id.clone()],
                    handler.clone(),
                    WindowCommand::AdoptPending(proj.id.clone()),
                ));
            }
        }

        commands.push(make_command(
            "source-add".into(),
            "Add Source…".into(),
            Some("Projects of another machine".into()),
            vec!["source".into(), "remote".into(), "server".into()],
            handler.clone(),
            WindowCommand::AddSource,
        ));
        for name in &ctx.sources {
            for (action, label, command) in [
                (
                    "refresh",
                    "Refresh",
                    WindowCommand::RefreshSource(name.clone()),
                ),
                ("edit", "Settings…", WindowCommand::EditSource(name.clone())),
            ] {
                commands.push(make_command(
                    format!("source:{name}:{action}"),
                    format!("Source {name}: {label}"),
                    None,
                    vec!["source".into(), name.clone(), action.into()],
                    handler.clone(),
                    command,
                ));
            }
        }

        if let Some(target_id) = &ctx.undo_target_project
            && let Some(proj) = ctx.projects.iter().find(|p| &p.id == target_id)
            && proj.can_undo
        {
            let (label, subtitle) = if proj.backend == BackendKind::Remote {
                (
                    format!("Undo Your Last Remote Change in {}", proj.name),
                    format!("Remote undo · {}", proj.id),
                )
            } else {
                (
                    format!("Undo Last Change in {}", proj.name),
                    format!("Git undo · {}", proj.id),
                )
            };
            commands.push(make_command(
                format!("undo:{}", proj.id),
                label,
                Some(subtitle),
                vec!["undo".into(), "revert".into(), proj.id.clone()],
                handler.clone(),
                WindowCommand::UndoProject(proj.id.clone()),
            ));
        }

        if let Some(focused) = &ctx.focused_task {
            let task = &focused.info;
            let key = if task.task_ref.key.number == 0 {
                "Task".to_string()
            } else {
                task.task_ref.key.to_string()
            };
            let base_id = format!("{}/{}", task.task_ref.project_id, task.task_ref.uid);

            if focused.capabilities.supports(Capability::ChangeState) {
                for state in &focused.allowed_transitions {
                    if state == &task.state {
                        continue;
                    }
                    commands.push(make_command(
                        format!("move:{base_id}:{state}"),
                        format!("Move {key} to {state}"),
                        Some(task.title.clone()),
                        vec!["move".into(), "state".into(), key.clone(), state.clone()],
                        handler.clone(),
                        WindowCommand::MoveTaskState {
                            task: task.task_ref.clone(),
                            state: state.clone(),
                        },
                    ));
                }
            }

            if focused.capabilities.supports(Capability::EditPriority) {
                for value in &focused.priorities.values {
                    let priority = Priority::from(value.clone());
                    if priority == task.priority {
                        continue;
                    }
                    let label = crate::views::glyphs::priority_label(&priority);
                    let label_lower = label.to_lowercase();
                    commands.push(make_command(
                        format!("priority:{base_id}:{label_lower}"),
                        format!("Set {key} Priority: {label}"),
                        Some(task.title.clone()),
                        vec!["priority".into(), key.clone(), label_lower],
                        handler.clone(),
                        WindowCommand::SetTaskPriority {
                            task: task.task_ref.clone(),
                            seen: focused.seen_priorities.clone(),
                            priority,
                        },
                    ));
                }
            }

            if focused.capabilities.supports(Capability::ChangeState) && !task.is_terminal {
                let mark_done_label = match &focused.completion_target {
                    FocusCompletionTarget::Resolved(term)
                        if focused.allowed_transitions.iter().any(|s| s == term) =>
                    {
                        Some(format!("Mark {key} Done ({term})"))
                    }
                    FocusCompletionTarget::Choose(states)
                        if states
                            .iter()
                            .any(|term| focused.allowed_transitions.iter().any(|s| s == term)) =>
                    {
                        Some(format!("Mark {key} Done…"))
                    }
                    _ => None,
                };
                if let Some(display_name) = mark_done_label {
                    commands.push(make_command(
                        format!("done:{base_id}"),
                        display_name,
                        Some(task.title.clone()),
                        vec!["done".into(), "complete".into(), key.clone()],
                        handler.clone(),
                        WindowCommand::MarkTaskDone(task.task_ref.clone()),
                    ));
                }
            }

            if task.has_markdown_file && focused.capabilities.supports(Capability::EditRawText) {
                commands.push(make_command(
                    format!("editor:{base_id}"),
                    format!("Open {key} in External Editor"),
                    Some(task.title.clone()),
                    vec![
                        "editor".into(),
                        "markdown".into(),
                        "open".into(),
                        key.clone(),
                    ],
                    handler.clone(),
                    WindowCommand::OpenExternalEditor(task.task_ref.clone()),
                ));
            }

            if focused.capabilities.supports(Capability::Delete) {
                commands.push(make_command(
                    format!("delete:{base_id}"),
                    format!("Delete {key}"),
                    Some(task.title.clone()),
                    vec!["delete".into(), "remove".into(), key],
                    handler.clone(),
                    WindowCommand::DeleteTask(task.task_ref.clone()),
                ));
            }
        }

        for mode in [ThemeMode::System, ThemeMode::Dark, ThemeMode::Light] {
            let label = match mode {
                ThemeMode::System => "System",
                ThemeMode::Dark => "Dark",
                ThemeMode::Light => "Light",
            };
            let subtitle = (mode == ctx.theme_mode).then(|| "Current theme".to_string());
            commands.push(make_command(
                format!("theme:{}", mode.as_str()),
                format!("Theme: {label}"),
                subtitle,
                vec!["theme".into(), "appearance".into(), mode.as_str().into()],
                handler.clone(),
                WindowCommand::SetThemeMode(mode),
            ));
        }

        for task in ctx.tasks.iter().take(MAX_TASK_COMMANDS) {
            let (display_name, key_keyword) = if task.task_ref.key.number == 0 {
                (task.title.clone(), None)
            } else {
                let key = task.task_ref.key.to_string();
                (format!("{key} · {}", task.title), Some(key))
            };
            let mut keywords = vec![
                task.task_ref.project_id.clone(),
                task.project_name.clone(),
                task.project_prefix.clone(),
                task.state.clone(),
            ];
            if let Some(key) = key_keyword {
                keywords.insert(0, key);
            }
            keywords.extend(task.tags.iter().cloned());
            keywords.extend(task.field_values.iter().cloned());
            commands.push(make_command(
                format!("task:{}/{}", task.task_ref.project_id, task.task_ref.uid),
                display_name,
                Some(format!("{} · {}", task.project_name, task.state)),
                keywords,
                handler.clone(),
                WindowCommand::OpenTask(task.task_ref.clone()),
            ));
        }

        commands
    }
}

pub fn build_contexts() -> Vec<gpui_shortcutkit::context::ContextDescriptor> {
    vec![
        ContextSpec::local::<AppAction>(CTX_APP)
            .display_name("Application")
            .build(),
        ContextSpec::local::<ListAction>(CTX_LIST)
            .display_name("Task List")
            .build(),
        ContextSpec::local::<DetailAction>(CTX_DETAIL)
            .display_name("Task Detail")
            .build(),
        ContextSpec::global::<GlobalAction>(CTX_GLOBAL)
            .display_name("Global")
            .build(),
    ]
}

pub fn build_mutually_exclusive_groups() -> Vec<BTreeSet<String>> {
    vec![BTreeSet::from([
        CTX_LIST.to_string(),
        CTX_DETAIL.to_string(),
    ])]
}

pub fn build_core_registry(
    store_path: &Path,
) -> Result<(ShortcutRegistry, Option<String>), RegistryError> {
    let mut core = ShortcutRegistry::new(build_contexts(), build_mutually_exclusive_groups())?;
    let store = FileStore::toml(store_path);
    let reload = core.attach_store(Box::new(store), Vec::new());
    let notice = match reload {
        ShortcutReloadResult::Reloaded => {
            if core.hints_enabled_override().is_none()
                && let Some(cadet_home) = store_path.parent()
            {
                let (prefs, prefs_err) = DesktopPrefs::load_from(cadet_home);
                if prefs_err.is_none() && !prefs.hints_enabled {
                    core.set_hints_enabled(false);
                }
            }
            None
        }
        ShortcutReloadResult::PendingSaveFailed(err)
        | ShortcutReloadResult::LoadFailed(err)
        | ShortcutReloadResult::ReloadedWithWritebackFailure(err) => {
            Some(format!("Shortcut persistence warning: {err}"))
        }
        ShortcutReloadResult::MigrationFailed(msg) => {
            Some(format!("Shortcut migration failed: {msg}"))
        }
    };
    Ok((core, notice))
}

fn block_delete_in_text_input(
    registry: &WeakEntity<GpuiShortcutRegistry>,
    window: Option<&Window>,
    cx: &App,
) -> bool {
    let Some(w) = window else {
        return false;
    };
    let Some(registry) = registry.upgrade() else {
        return true;
    };
    let reg = registry.read(cx);
    // Gate only real text inputs (Input/Editor), not CadetControl focusable widgets.
    !reg.is_window_owned(w.window_handle().window_id())
        && is_text_input_focused(w, &FocusGateConfig::default())
}

struct OpenPaletteSheet {
    window: AnyWindowHandle,
    view: WeakEntity<CommandPaletteView>,
    view_id: EntityId,
    _release_sub: Subscription,
}

pub struct ShortcutRuntime {
    pub registry: Entity<GpuiShortcutRegistry>,
    pub hint_presenter: Entity<ShortcutHintPresenter>,
    pub palette: Entity<CommandPalette>,
    pub command_provider: CadetCommandProvider,
    pub global_activator: Option<Entity<SystemGlobalActivator>>,
    pub global_activator_error: Option<String>,
    store_path: PathBuf,
    persistence_notice: Rc<RefCell<Option<String>>>,
    on_persistence_notice: Rc<RefCell<Option<PersistenceNoticeHandler>>>,
    global_activator_notice: Rc<RefCell<Option<String>>>,
    on_global_activator_notice: Rc<RefCell<Option<PersistenceNoticeHandler>>>,
    palette_sheet: Rc<RefCell<Option<OpenPaletteSheet>>>,
    legend_view: Rc<RefCell<Option<WeakEntity<KeyBindingsLegendView>>>>,
    _subscriptions: Vec<Subscription>,
}

fn format_global_activator_status(
    status: &BTreeMap<BindingId, GlobalBindingStatus>,
    registry: &GpuiShortcutRegistry,
) -> Option<String> {
    let mut errors = Vec::new();
    for (binding_id, binding_status) in status {
        let detail = match binding_status {
            GlobalBindingStatus::Registered | GlobalBindingStatus::Paused => continue,
            GlobalBindingStatus::UnsupportedTrigger => "unsupported global shortcut trigger",
            GlobalBindingStatus::ShadowedBySystem => "shortcut is shadowed by a system shortcut",
            GlobalBindingStatus::Failed(GlobalFailureReason::RegistrationRejected) => {
                "OS rejected global hotkey registration"
            }
            GlobalBindingStatus::Failed(GlobalFailureReason::ReregistrationFailed) => {
                "failed to re-register global hotkey"
            }
        };
        let label = registry
            .core()
            .action_definition(&binding_id.action_ref)
            .map(|def| def.display_name.as_str())
            .unwrap_or(binding_id.action_ref.action_id.as_str());
        errors.push(format!("{label}: {detail}"));
    }
    (!errors.is_empty()).then(|| errors.join("; "))
}

pub fn build_shortcut_registry(
    cadet_home: &Path,
    enable_global_hotkeys: bool,
    cx: &mut App,
) -> ShortcutRuntime {
    let store_path = cadet_home.join(SHORTCUTS_FILE);
    let (core, initial_notice) =
        build_core_registry(&store_path).expect("cadet shortcut registry definition must be valid");
    let registry = cx.new(|_| {
        let mut reg = GpuiShortcutRegistry::new(core);
        let mut focus_gate = FocusGateConfig::default();
        focus_gate
            .text_input_contexts
            .push(crate::views::a11y::CADET_CONTROL_CONTEXT.to_string());
        reg.set_focus_gate_config(focus_gate);
        reg
    });
    init_registry(registry.clone(), cx);

    let persistence_notice = Rc::new(RefCell::new(initial_notice));
    let on_persistence_notice: Rc<RefCell<Option<PersistenceNoticeHandler>>> =
        Rc::new(RefCell::new(None));

    let notice_ref = Rc::clone(&persistence_notice);
    let handler_ref = Rc::clone(&on_persistence_notice);
    let save_sub = cx.subscribe(&registry, move |_, event: &RegistryEvent, cx| {
        if let RegistryEvent::SaveResult(result) = event {
            let next = match result {
                ShortcutSaveResult::Saved(_) => None,
                ShortcutSaveResult::Failed { error, .. } => {
                    Some(format!("Failed to save shortcuts: {error}"))
                }
            };
            *notice_ref.borrow_mut() = next.clone();
            let cb = handler_ref.borrow().clone();
            if let Some(cb) = cb {
                cb(next, cx);
            }
        }
    });

    let hint_presenter =
        cx.new(|cx| ShortcutHintPresenter::new(registry.clone(), HintHUDOptions::default(), cx));
    let palette = cx.new(|cx| CommandPalette::new(registry.clone(), cx));
    let command_provider = CadetCommandProvider::new();
    let provider_for_palette = command_provider.clone();
    palette.update(cx, |p, cx| {
        p.add_command_provider(COMMAND_SOURCE_ID, provider_for_palette, cx)
            .expect("cadet command provider registration must succeed");
    });

    let mut subscriptions = vec![save_sub];
    let mut global_activator = None;
    let mut global_activator_error = None;
    let global_activator_notice = Rc::new(RefCell::new(None));
    let on_global_activator_notice: Rc<RefCell<Option<PersistenceNoticeHandler>>> =
        Rc::new(RefCell::new(None));

    if enable_global_hotkeys {
        let activator = cx.new(|_| SystemGlobalActivator::new());
        let start_res = activator.update(cx, |a, cx| a.start(registry.clone(), cx));
        match start_res {
            Ok(()) => {
                let initial =
                    format_global_activator_status(activator.read(cx).status(), registry.read(cx));
                *global_activator_notice.borrow_mut() = initial.clone();
                global_activator_error = initial;
                let reg_for_obs = registry.clone();
                let notice_ref = Rc::clone(&global_activator_notice);
                let handler_ref = Rc::clone(&on_global_activator_notice);
                subscriptions.push(cx.observe(&activator, move |act, cx| {
                    let next =
                        format_global_activator_status(act.read(cx).status(), reg_for_obs.read(cx));
                    if *notice_ref.borrow() != next {
                        *notice_ref.borrow_mut() = next.clone();
                        let cb = handler_ref.borrow().clone();
                        if let Some(cb) = cb {
                            cb(next, cx);
                        }
                    }
                }));
            }
            Err(err) => {
                let msg = err.to_string();
                *global_activator_notice.borrow_mut() = Some(msg.clone());
                global_activator_error = Some(msg);
            }
        }
        global_activator = Some(activator);
    }

    ShortcutRuntime {
        registry,
        hint_presenter,
        palette,
        command_provider,
        global_activator,
        global_activator_error,
        store_path,
        persistence_notice,
        on_persistence_notice,
        global_activator_notice,
        on_global_activator_notice,
        palette_sheet: Rc::new(RefCell::new(None)),
        legend_view: Rc::new(RefCell::new(None)),
        _subscriptions: subscriptions,
    }
}

impl ShortcutRuntime {
    pub fn store_path(&self) -> &Path {
        &self.store_path
    }

    pub fn persistence_notice(&self) -> Option<String> {
        self.persistence_notice.borrow().clone()
    }

    pub fn set_persistence_notice_handler(
        &self,
        handler: impl Fn(Option<String>, &mut App) + 'static,
    ) {
        *self.on_persistence_notice.borrow_mut() = Some(Rc::new(handler));
    }

    pub fn global_activator_notice(&self) -> Option<String> {
        self.global_activator_notice.borrow().clone()
    }

    pub fn set_global_activator_notice_handler(
        &self,
        handler: impl Fn(Option<String>, &mut App) + 'static,
    ) {
        *self.on_global_activator_notice.borrow_mut() = Some(Rc::new(handler));
    }

    pub fn set_command_source(&self, source: impl Fn(&str, &App) -> CommandContext + 'static) {
        self.command_provider.set_source(Rc::new(source));
    }

    pub fn set_command_handler(
        &self,
        handler: impl Fn(WindowCommand, Option<&mut Window>, &mut App) + 'static,
        cx: &mut App,
    ) {
        let handler: CommandHandler = Rc::new(handler);
        self.command_provider.set_handler(Rc::clone(&handler));

        let weak_registry = self.registry.downgrade();
        self.registry.update(cx, |reg, _| {
            for &action in AppAction::all() {
                let handler = Rc::clone(&handler);
                reg.register_action_handler(CTX_APP, action, move |_, window, cx| {
                    handler(WindowCommand::App(action), window, cx);
                });
            }
            for &action in ListAction::all() {
                let handler = Rc::clone(&handler);
                if action == ListAction::DeleteTask {
                    let registry = weak_registry.clone();
                    reg.register_action_handler(CTX_LIST, action, move |_, window, cx| {
                        if block_delete_in_text_input(&registry, window.as_deref(), cx) {
                            return;
                        }
                        handler(WindowCommand::List(action), window, cx);
                    });
                } else {
                    reg.register_action_handler(CTX_LIST, action, move |_, window, cx| {
                        handler(WindowCommand::List(action), window, cx);
                    });
                }
            }
            for &action in DetailAction::all() {
                let handler = Rc::clone(&handler);
                if action == DetailAction::DeleteTask {
                    let registry = weak_registry.clone();
                    reg.register_action_handler(CTX_DETAIL, action, move |_, window, cx| {
                        if block_delete_in_text_input(&registry, window.as_deref(), cx) {
                            return;
                        }
                        handler(WindowCommand::Detail(action), window, cx);
                    });
                } else {
                    reg.register_action_handler(CTX_DETAIL, action, move |_, window, cx| {
                        handler(WindowCommand::Detail(action), window, cx);
                    });
                }
            }
            for &action in GlobalAction::all() {
                let handler = Rc::clone(&handler);
                reg.register_action_handler(CTX_GLOBAL, action, move |_, window, cx| {
                    handler(WindowCommand::Global(action), window, cx);
                });
            }
        });
    }

    pub fn activate_context(
        &self,
        window_id: WindowId,
        context_id: &str,
        cx: &mut App,
    ) -> Result<ActiveContextGuard, RegistryError> {
        self.registry.update(cx, |reg, cx| {
            reg.activate_context(window_id, context_id, cx)
        })
    }

    pub fn interrupt_pending_chords(&self, window_id: WindowId, cx: &mut App) {
        self.registry.update(cx, |reg, _| {
            reg.interrupt(window_id);
        });
    }

    pub fn open_palette_sheet(
        &self,
        theme: &CadetPalette,
        window: &mut Window,
        cx: &mut App,
        on_dismiss: impl FnOnce(&mut Window, &mut App) + 'static,
    ) -> Option<Entity<CommandPaletteView>> {
        let handle = window.window_handle();
        if let Some(open) = self.palette_sheet.borrow().as_ref()
            && open.window == handle
            && open.view.upgrade().is_some()
            && window.has_active_dialog(cx)
        {
            return None;
        }
        if let Some(stale) = self.palette_sheet.borrow_mut().take()
            && let Some(stale_view) = stale.view.upgrade()
        {
            stale_view.update(cx, |v, cx| {
                v.session_mut().dismiss();
                v.release_ownership(cx);
            });
        }
        let appearance = palette_appearance_from_theme(theme);
        let palette = self.palette.clone();
        let slot = Rc::clone(&self.palette_sheet);
        let dismiss_slot = Rc::clone(&slot);
        let view_id_cell = Rc::new(RefCell::new(None::<EntityId>));
        let dismiss_view_id = Rc::clone(&view_id_cell);
        let view =
            open_command_palette_sheet(palette, appearance, window, cx, move |window, cx| {
                if let Some(target_id) = *dismiss_view_id.borrow() {
                    let mut open = dismiss_slot.borrow_mut();
                    if open.as_ref().is_some_and(|s| s.view_id == target_id) {
                        *open = None;
                    }
                }
                on_dismiss(window, cx);
            });
        let view_id = view.entity_id();
        *view_id_cell.borrow_mut() = Some(view_id);
        let release_slot = Rc::clone(&slot);
        let release_sub = cx.observe_release(&view, move |_, _| {
            let mut open = release_slot.borrow_mut();
            if open.as_ref().is_some_and(|s| s.view_id == view_id) {
                *open = None;
            }
        });
        *self.palette_sheet.borrow_mut() = Some(OpenPaletteSheet {
            window: handle,
            view: view.downgrade(),
            view_id,
            _release_sub: release_sub,
        });
        Some(view)
    }

    pub fn active_palette_view(&self) -> Option<Entity<CommandPaletteView>> {
        self.palette_sheet
            .borrow()
            .as_ref()
            .and_then(|s| s.view.upgrade())
    }

    pub fn active_legend_view(&self) -> Option<Entity<KeyBindingsLegendView>> {
        self.legend_view.borrow().as_ref().and_then(|w| w.upgrade())
    }

    pub fn open_legend_sheet(&self, window: &mut Window, cx: &mut App) -> DialogId {
        let (id, view) = open_legend_sheet_with_view(self.registry.clone(), window, cx);
        *self.legend_view.borrow_mut() = Some(view.downgrade());
        id
    }

    pub fn dispatch_global_action(&self, action: GlobalAction, cx: &mut App) {
        GpuiShortcutRegistry::dispatch_global_action(
            &self.registry,
            &ActionRef::new(CTX_GLOBAL, action.id()),
            cx,
        );
    }

    pub fn primary_shortcut_label(
        &self,
        context_id: &str,
        action_id: &str,
        cx: &App,
    ) -> Option<String> {
        self.registry
            .read(cx)
            .display_strings_for(&ActionRef::new(context_id, action_id), Platform::current())
            .into_iter()
            .next()
    }

    pub fn matches_text_editing_binding(
        &self,
        context_id: &str,
        action_id: &str,
        keystroke: &gpui::Keystroke,
        cx: &App,
    ) -> bool {
        let Some(step) = keystroke_to_step(keystroke) else {
            return false;
        };
        if !is_standard_text_editing_shortcut(&step) {
            return false;
        }
        let Some(pressed) = keystroke_to_shortcut(keystroke) else {
            return false;
        };
        self.registry
            .read(cx)
            .shortcuts_for(&ActionRef::new(context_id, action_id))
            .contains(&pressed)
    }
}

pub fn palette_appearance_from_theme(palette: &CadetPalette) -> CommandPaletteAppearance {
    CommandPaletteAppearance {
        size: CommandPaletteSize::Medium,
        shortcut_style: Some(CommandShortcutStyle::Compact),
        text_color: Some(palette.text_primary),
        secondary_text_color: Some(palette.text_secondary),
        selection_color: Some(palette.surface_selected),
        background_color: Some(palette.surface_elevated),
        ..CommandPaletteAppearance::default()
    }
}

pub fn open_legend_sheet(
    registry: Entity<GpuiShortcutRegistry>,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    open_legend_sheet_with_view(registry, window, cx).0
}

fn open_legend_sheet_with_view(
    registry: Entity<GpuiShortcutRegistry>,
    window: &mut Window,
    cx: &mut App,
) -> (DialogId, Entity<KeyBindingsLegendView>) {
    let window_id = window.window_handle().window_id();
    let ownership: Rc<RefCell<Option<WindowKeyboardOwnership>>> =
        Rc::new(RefCell::new(Some(registry.update(cx, |reg, cx| {
            reg.acquire_keyboard_ownership(window_id, cx)
        }))));
    let legend_view = cx.new(|cx| {
        KeyBindingsLegendView::live(
            registry,
            LegendStyle::Embedded,
            None,
            LegendOptions::default()
                .with_columns(LegendColumns::Fixed(2))
                .with_size(LegendSize::Medium),
            cx,
        )
    });
    let view_for_dialog = legend_view.clone();
    let on_close_guard = Rc::clone(&ownership);
    let on_cancel_guard = Rc::clone(&ownership);
    let dialog_id = window.open_dialog(cx, move |dialog, _, _| {
        let on_close = Rc::clone(&on_close_guard);
        let on_cancel = Rc::clone(&on_cancel_guard);
        dialog
            .title("Keyboard Shortcuts")
            .w(px(680.0))
            .close_button(true)
            .overlay_closable(true)
            .keyboard(true)
            .on_cancel(move |_, _, cx| {
                if let Some(guard) = on_cancel.borrow_mut().take() {
                    guard.release(cx);
                }
                true
            })
            .on_close(move |_, _, cx| {
                if let Some(guard) = on_close.borrow_mut().take() {
                    guard.release(cx);
                }
            })
            .child(
                div()
                    .id("cadet-legend-scroll")
                    .w_full()
                    .max_h(px(500.0))
                    .overflow_y_scroll()
                    .p_4()
                    .child(view_for_dialog.clone()),
            )
    });
    (dialog_id, legend_view)
}

// Where Preferences opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsTarget {
    Shortcuts,
    NewSource,
    Source(Option<String>),
    List,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    Shortcuts,
    Sources,
    List,
}

impl SettingsTarget {
    fn section(&self) -> SettingsSection {
        match self {
            SettingsTarget::Shortcuts => SettingsSection::Shortcuts,
            SettingsTarget::NewSource | SettingsTarget::Source(_) => SettingsSection::Sources,
            SettingsTarget::List => SettingsSection::List,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub enum SecondaryWindowSlot {
    #[default]
    Closed,
    Opening,
    Open(AnyWindowHandle),
}

impl SecondaryWindowSlot {
    pub fn handle(self) -> Option<AnyWindowHandle> {
        match self {
            Self::Open(handle) => Some(handle),
            Self::Closed | Self::Opening => None,
        }
    }
}

#[derive(Default, PartialEq)]
pub struct SettingsData {
    pub theme_mode: ThemeMode,
    pub persistence_notice: Option<String>,
    pub global_error: Option<String>,
    pub sources: Option<SourceList>,
    pub list: Option<ListSettings>,
}

pub type ThemeModeSetter = Rc<dyn Fn(ThemeMode, &mut App)>;
pub type HintsToggleHandler = Rc<dyn Fn(bool, &mut App)>;

#[derive(Clone)]
pub struct SettingsCallbacks {
    pub data: Entity<SettingsData>,
    pub set_theme_mode: ThemeModeSetter,
    pub set_hints_enabled: HintsToggleHandler,
    pub change_list: ListChangeHandler,
    pub source_actions: SourceActions,
}

pub struct SettingsWindow {
    registry: Entity<GpuiShortcutRegistry>,
    preferences_view: Entity<ShortcutPreferencesView>,
    sources_view: Entity<SourcesView>,
    list_view: Entity<ListSettingsView>,
    section: SettingsSection,
    callbacks: SettingsCallbacks,
    last_hints_enabled: bool,
    _subscriptions: Vec<Subscription>,
}

impl SettingsWindow {
    pub fn new(
        registry: Entity<GpuiShortcutRegistry>,
        callbacks: SettingsCallbacks,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let preferences_view = cx.new(|cx| {
            ShortcutPreferencesView::new(
                registry.clone(),
                KeyBindingsPresentation::Standalone {
                    search: true,
                    layout: ContextLayout::Picker,
                },
                KeyBindingsStyle::Regular,
                window,
                cx,
            )
        });
        let last_hints_enabled = registry.read(cx).hints_enabled();
        let reg_sub = cx.observe(&registry, |this, reg, cx| {
            let reg_ref = reg.read(cx);
            let now = reg_ref.hints_enabled();
            if now != this.last_hints_enabled {
                this.last_hints_enabled = now;
                if !reg_ref.core().is_write_blocked_by_load_error() {
                    (this.callbacks.set_hints_enabled)(now, cx);
                }
            }
            cx.notify();
        });
        let data_sub = cx.observe(&callbacks.data, |_, _, cx| cx.notify());
        let sources_view = cx.new(|cx| {
            SourcesView::new(callbacks.data.clone(), callbacks.source_actions.clone(), cx)
        });
        let list_view = cx.new(|cx| {
            ListSettingsView::new(callbacks.data.clone(), callbacks.change_list.clone(), cx)
        });
        Self {
            registry,
            preferences_view,
            sources_view,
            list_view,
            section: SettingsSection::Shortcuts,
            callbacks,
            last_hints_enabled,
            _subscriptions: vec![reg_sub, data_sub],
        }
    }

    pub fn sources_view(&self) -> &Entity<SourcesView> {
        &self.sources_view
    }

    pub fn show(&mut self, target: SettingsTarget, window: &mut Window, cx: &mut Context<Self>) {
        self.section = target.section();
        self.sources_view.update(cx, |view, cx| match target {
            SettingsTarget::NewSource => view.open_new(window, cx),
            SettingsTarget::Source(Some(name)) => view.open_source(&name, window, cx),
            SettingsTarget::Source(None) => view.focus_list(cx),
            SettingsTarget::Shortcuts | SettingsTarget::List => {}
        });
        cx.notify();
    }

    pub fn preferences_view(&self) -> &Entity<ShortcutPreferencesView> {
        &self.preferences_view
    }

    pub fn set_theme_mode(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        (self.callbacks.set_theme_mode)(mode, cx);
        cx.notify();
    }

    pub fn set_hints_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.last_hints_enabled = enabled;
        self.registry.update(cx, |reg, cx| {
            reg.set_hints_enabled(enabled, cx);
        });
        if !self
            .registry
            .read(cx)
            .core()
            .is_write_blocked_by_load_error()
        {
            (self.callbacks.set_hints_enabled)(enabled, cx);
        }
        cx.notify();
    }

    fn render_notice(id: &'static str, label: String, cx: &App) -> AnyElement {
        let theme = cx.theme();
        crate::views::a11y::live_alert(id, label)
            .w_full()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(theme.warning)
            .text_xs()
            .text_color(theme.warning)
            .into_any_element()
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let data = self.callbacks.data.read(cx);
        let theme_mode = data.theme_mode;
        let persistence_notice = data.persistence_notice.clone();
        let global_error = data.global_error.clone();
        let theme_idx = match theme_mode {
            ThemeMode::System => 0,
            ThemeMode::Dark => 1,
            ThemeMode::Light => 2,
        };
        let border = cx.theme().border;
        let bg = cx.theme().background;
        let secondary = cx.theme().secondary;
        let muted = cx.theme().muted_foreground;
        let weak_theme = cx.weak_entity();
        let current = self.section;
        let section = |label: &'static str, target: SettingsTarget| {
            let is_shown = current == target.section();
            let a11y_label = if is_shown {
                format!("{label}, current")
            } else {
                label.to_string()
            };
            Button::new(label)
                .small()
                .ghost()
                .selected(is_shown)
                .label(label)
                .accessibility_label(a11y_label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.show(target.clone(), window, cx);
                }))
        };
        let body = match self.section {
            SettingsSection::Shortcuts => self.preferences_view.clone().into_any_element(),
            SettingsSection::Sources => self.sources_view.clone().into_any_element(),
            SettingsSection::List => self.list_view.clone().into_any_element(),
        };

        let content = v_flex()
            .size_full()
            .bg(bg)
            .child(
                h_flex()
                    .w_full()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(border)
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        h_flex()
                            .id("settings-nav-toolbar")
                            .role(gpui::Role::Toolbar)
                            .aria_label("Preferences sections")
                            .gap_1()
                            .child(section("Shortcuts", SettingsTarget::Shortcuts))
                            .child(section("Sources", SettingsTarget::Source(None)))
                            .child(section("List", SettingsTarget::List)),
                    )
                    .child(
                        h_flex().gap_4().items_center().child(
                            h_flex()
                                .id("settings-theme-group")
                                .role(gpui::Role::Group)
                                .aria_label("Theme")
                                .gap_2()
                                .items_center()
                                .child(
                                    crate::views::a11y::accessible_label_node(
                                        "settings-theme-label",
                                        "Theme",
                                    )
                                    .text_xs()
                                    .text_color(muted),
                                )
                                .child(
                                    TabBar::new("cadet-settings-theme")
                                        .segmented()
                                        .small()
                                        .selected_index(theme_idx)
                                        .on_click(move |idx, _, cx| {
                                            let mode = match *idx {
                                                0 => ThemeMode::System,
                                                1 => ThemeMode::Dark,
                                                _ => ThemeMode::Light,
                                            };
                                            let _ = weak_theme.update(cx, |this, cx| {
                                                this.set_theme_mode(mode, cx);
                                            });
                                        })
                                        .child(Tab::new().label("System"))
                                        .child(Tab::new().label("Dark"))
                                        .child(Tab::new().label("Light")),
                                ),
                        ),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .p_4()
                    .gap_3()
                    .when_some(persistence_notice, |el, msg| {
                        el.child(Self::render_notice("settings-persistence-notice", msg, cx))
                    })
                    .when_some(global_error, |el, msg| {
                        el.child(Self::render_notice(
                            "settings-global-error",
                            format!("Global hotkey unavailable: {msg}"),
                            cx,
                        ))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .p_3()
                            .rounded_md()
                            .border_1()
                            .border_color(border)
                            .bg(secondary)
                            .child(body),
                    ),
            );

        ShortcutHost::new(self.registry.clone(), content)
    }
}

pub struct SettingsWindowController {
    slot: Rc<RefCell<SecondaryWindowSlot>>,
    active_view: Rc<RefCell<Option<WeakEntity<SettingsWindow>>>>,
    data: RefCell<Option<WeakEntity<SettingsData>>>,
    _close_sub: Subscription,
}

impl SettingsWindowController {
    pub fn new(cx: &mut App) -> Self {
        let slot = Rc::new(RefCell::new(SecondaryWindowSlot::Closed));
        let active_view = Rc::new(RefCell::new(None));
        let slot_for_close = Rc::clone(&slot);
        let view_for_close = Rc::clone(&active_view);
        let close_sub = cx.on_window_closed(move |_, window_id| {
            let mut guard = slot_for_close.borrow_mut();
            if matches!(*guard, SecondaryWindowSlot::Open(h) if h.window_id() == window_id) {
                *guard = SecondaryWindowSlot::Closed;
                *view_for_close.borrow_mut() = None;
            }
        });
        Self {
            slot,
            active_view,
            data: RefCell::new(None),
            _close_sub: close_sub,
        }
    }

    pub fn slot(&self) -> SecondaryWindowSlot {
        *self.slot.borrow()
    }

    pub fn active_view(&self) -> Option<Entity<SettingsWindow>> {
        self.active_view.borrow().as_ref().and_then(|w| w.upgrade())
    }

    pub(crate) fn update_data(&self, snapshot: impl FnOnce() -> SettingsData, cx: &mut App) {
        let data = self.data.borrow().as_ref().and_then(WeakEntity::upgrade);
        if let Some(data) = data {
            data.update(cx, |data, cx| {
                let next = snapshot();
                if *data != next {
                    *data = next;
                    cx.notify();
                }
            });
        }
    }

    pub fn source_changed(&self, name: String, result: Result<(), RemoteProblem>, cx: &mut App) {
        if let Some(view) = self.active_view() {
            let sources = view.read(cx).sources_view.clone();
            sources.update(cx, |view, cx| view.source_changed(&name, result, cx));
        }
    }

    pub fn open_or_focus(
        &self,
        registry: Entity<GpuiShortcutRegistry>,
        callbacks: SettingsCallbacks,
        target: Option<SettingsTarget>,
        cx: &mut App,
    ) {
        match *self.slot.borrow() {
            SecondaryWindowSlot::Opening => return,
            SecondaryWindowSlot::Open(handle) => {
                if cx.windows().contains(&handle) {
                    let view = self.active_view();
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, cx| {
                            if let Some((view, target)) = view.zip(target) {
                                view.update(cx, |view, cx| view.show(target, window, cx));
                            }
                            window.activate_window();
                        });
                        cx.activate(true);
                    });
                    return;
                }
                *self.slot.borrow_mut() = SecondaryWindowSlot::Closed;
                *self.active_view.borrow_mut() = None;
            }
            SecondaryWindowSlot::Closed => {}
        }

        *self.slot.borrow_mut() = SecondaryWindowSlot::Opening;
        *self.data.borrow_mut() = Some(callbacks.data.downgrade());
        let bounds = Bounds::centered(None, size(px(820.0), px(620.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("Cadet Preferences".into()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let slot = Rc::clone(&self.slot);
        let active_view = Rc::clone(&self.active_view);
        let open_task = cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| SettingsWindow::new(registry, callbacks, window, cx));
            *active_view.borrow_mut() = Some(view.downgrade());
            if let Some(target) = target {
                view.update(cx, |view, cx| view.show(target, window, cx));
            }
            window.activate_window();
            cx.new(|cx| Root::new(view, window, cx))
        });

        let active_view_err = Rc::clone(&self.active_view);
        cx.spawn(async move |_| match open_task.await {
            Ok(handle) => {
                *slot.borrow_mut() = SecondaryWindowSlot::Open(handle.into());
            }
            Err(err) => {
                eprintln!("failed to open preferences window: {err:#}");
                *slot.borrow_mut() = SecondaryWindowSlot::Closed;
                *active_view_err.borrow_mut() = None;
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::ProjectSnapshot;
    use cadet_core::{FieldValue, TaskKey};
    use cadet_registry::Project;
    use cadet_store_sqlite::TaskSummary;
    use gpui::{FocusHandle, Focusable, Keystroke, Modifiers, TestAppContext, VisualTestContext};
    use gpui_component::input::{Input, InputState};
    use gpui_shortcutkit::SAVE_DEBOUNCE_DURATION;
    use gpui_shortcutkit::shortcut::Shortcut;
    use std::collections::BTreeMap;
    use std::time::Duration;

    fn sample_cfg(transitions: &str) -> ProjectConfig {
        ProjectConfig::parse(&format!(
            "[project]\nid = \"p\"\nname = \"Proj\"\nprefix = \"PRJ\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\n\
             initial = \"todo\"\nterminal = [\"done\"]\n{transitions}"
        ))
        .unwrap()
    }

    fn sample_row(project_id: &str, uid: &str, num: u32, title: &str, state: &str) -> TaskRow {
        TaskRow {
            progress: None,
            project_id: project_id.into(),
            project_name: format!("Project {project_id}"),
            project_prefix: "PRJ".into(),
            backend: BackendKind::Markdown,
            summary: TaskSummary {
                uid: uid.into(),
                key: TaskKey::new("PRJ", num),
                title: title.into(),
                state: state.into(),
                updated: None,
                due: None,
                priority: Priority::Normal,
                tags: vec!["tag1".into()],
                depends_on: Vec::new(),
                parent: None,
                fields: BTreeMap::new(),
            },
            waits: Vec::new(),
            is_eligible: true,
            eligibility_unknown: false,
            is_terminal: state == "done",
            is_overdue: false,
            is_due_today: false,
        }
    }

    fn sample_project(id: &str, tasks: Vec<TaskRow>, cfg: ProjectConfig) -> ProjectSnapshot {
        ProjectSnapshot {
            project: Project {
                id: id.into(),
                path: Some(PathBuf::from("/tmp/p")),
                place: None,
                backend: BackendKind::Markdown,
                url: None,
                remote_project: None,
                token_env: None,
                source: None,
                dirs: Vec::new(),
            },
            config: Some(cfg),
            tasks,
            warnings: Vec::new(),
            error: None,
            lock_busy: false,
            pending_adoption: 2,
            earliest_pending_since_ms: None,
            can_undo: true,
            reconciled_clean: true,
            known_paths: std::collections::HashSet::new(),
            db_stamp: None,
            md_stamp: None,
            remote: None,
        }
    }

    struct TestHostView {
        registry: Entity<GpuiShortcutRegistry>,
        focus_handle: FocusHandle,
        input: Entity<InputState>,
    }

    impl TestHostView {
        fn new(
            registry: Entity<GpuiShortcutRegistry>,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) -> Self {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
            Self {
                registry,
                focus_handle: cx.focus_handle(),
                input,
            }
        }
    }

    impl Focusable for TestHostView {
        fn focus_handle(&self, _cx: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }

    impl Render for TestHostView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let content = v_flex()
                .size_full()
                .track_focus(&self.focus_handle)
                .child(Input::new(&self.input));
            ShortcutHost::new(self.registry.clone(), content)
        }
    }

    #[test]
    fn registry_builds_with_zero_conflicts_and_persists_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join(SHORTCUTS_FILE);
        let (mut core, notice) = build_core_registry(&store_path).unwrap();
        assert_eq!(notice, None);
        assert!(core.default_level_conflicts().is_empty());
        assert!(core.conflicts().is_empty());

        let action = ActionRef::new(CTX_APP, AppAction::NewTask.id());
        let rebound = Shortcut::parse_ascii("opt+cmd+n").unwrap();
        core.set_shortcuts(&action, vec![rebound.clone()]).unwrap();
        let saved = core.save();
        assert!(matches!(saved, Some(ShortcutSaveResult::Saved(_))));
        assert!(store_path.exists());

        let (reloaded, notice) = build_core_registry(&store_path).unwrap();
        assert_eq!(notice, None);
        assert_eq!(reloaded.shortcuts_for(&action), vec![rebound]);

        let quick_capture = ActionRef::new(CTX_GLOBAL, GlobalAction::QuickCapture.id());
        assert!(reloaded.shortcuts_for(&quick_capture).is_empty());
        let legend = ActionRef::new(CTX_APP, AppAction::ShowLegend.id());
        assert_eq!(
            reloaded.shortcuts_for(&legend),
            vec![Shortcut::parse_ascii("shift+/").unwrap()]
        );
        let delete = ActionRef::new(CTX_LIST, ListAction::DeleteTask.id());
        assert_eq!(
            reloaded.shortcuts_for(&delete),
            vec![Shortcut::parse_ascii("shift+cmd+backspace").unwrap()]
        );
    }

    #[gpui::test]
    fn command_provider_caps_tasks_has_no_diagnostics_and_respects_transitions(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let runtime = cx.update(|cx| build_shortcut_registry(dir.path(), false, cx));
        assert!(runtime.global_activator.is_none());

        let mut model = AppModel::new(dir.path().to_path_buf(), ThemeMode::Dark);
        let cfg = sample_cfg("[workflow.transitions]\ntodo = [\"doing\"]\ndoing = [\"done\"]\n");
        let mut tasks: Vec<TaskRow> = (1..=120)
            .map(|n| sample_row("p", &format!("u-{n}"), n, &format!("Task {n}"), "todo"))
            .collect();
        let mut ship_task = sample_row("p", "u-121", 121, "Ship desktop", "todo");
        ship_task.summary.key = TaskKey::new("CADET", 12);
        ship_task
            .summary
            .fields
            .insert("owner".into(), FieldValue::Str("alice-unique".into()));
        tasks.push(ship_task);
        model
            .snapshot
            .projects
            .push(sample_project("p", tasks, cfg));
        model.select(TaskRef {
            project_id: "p".into(),
            uid: "u-1".into(),
            key: TaskKey::new("PRJ", 1),
        });
        model.last_mutated_project = Some("p".into());

        runtime.set_command_source(move |query, _| CommandContext::from_model(&model, query));

        cx.read(|cx| {
            let palette = runtime.palette.read(cx);
            assert!(palette.source_diagnostics("", cx).is_empty());
            assert!(palette.source_diagnostics("Task 1", cx).is_empty());
        });

        let commands = cx.read(|cx| runtime.command_provider.commands("", cx));
        let task_commands = commands
            .iter()
            .filter(|cmd| {
                matches!(&cmd.id, CommandId::Custom { command_id, .. } if command_id.starts_with("task:"))
            })
            .count();
        assert_eq!(task_commands, MAX_TASK_COMMANDS);

        let names: Vec<&str> = commands.iter().map(|c| c.display_name.as_str()).collect();
        assert!(names.contains(&"Move PRJ-1 to doing"));
        assert!(!names.contains(&"Move PRJ-1 to done"));
        assert!(!names.contains(&"Mark PRJ-1 Done (done)"));
        assert!(names.contains(&"Adopt 2 Pending in Proj"));
        assert!(names.contains(&"Undo Last Change in Proj"));
        assert!(names.contains(&"Open PRJ-1 in External Editor"));
        assert!(names.contains(&"Delete PRJ-1"));
        assert!(names.contains(&"Theme: Dark"));

        let filtered = cx.read(|cx| runtime.command_provider.commands("Task 12", cx));
        let filtered_task_count = filtered
            .iter()
            .filter(|cmd| {
                matches!(&cmd.id, CommandId::Custom { command_id, .. } if command_id.starts_with("task:"))
            })
            .count();
        assert!(filtered_task_count > 0 && filtered_task_count <= MAX_TASK_COMMANDS);

        let window = cx.add_window(|window, cx| {
            let host = cx.new(|cx| TestHostView::new(runtime.registry.clone(), window, cx));
            Root::new(host, window, cx)
        });
        let window_id = window.window_id();
        cx.read(|cx| {
            let palette = runtime.palette.read(cx);
            for query in ["sd", "cadet 12", "alice-unique", "Task 115"] {
                let scored = palette.scored_commands(query, window_id, cx);
                let expected = if query == "Task 115" {
                    "PRJ-115 · Task 115"
                } else {
                    "CADET-12 · Ship desktop"
                };
                assert!(
                    scored
                        .iter()
                        .any(|item| item.command.display_name == expected),
                    "expected `{expected}` for query `{query}`, got: {:?}",
                    scored
                        .iter()
                        .map(|item| item.command.display_name.as_str())
                        .collect::<Vec<_>>()
                );
            }
        });
    }

    #[gpui::test]
    fn context_swap_chords_legend_ownership_and_focus_gate(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let runtime = cx.update(|cx| build_shortcut_registry(dir.path(), false, cx));
        let fired = Rc::new(RefCell::new(Vec::<WindowCommand>::new()));
        let fired_cb = Rc::clone(&fired);
        cx.update(|cx| {
            runtime.set_command_handler(
                move |cmd, _, _| {
                    fired_cb.borrow_mut().push(cmd);
                },
                cx,
            );
        });

        let mut host_slot = None;
        let window = cx.add_window(|window, cx| {
            let host = cx.new(|cx| TestHostView::new(runtime.registry.clone(), window, cx));
            host_slot = Some(host.clone());
            Root::new(host, window, cx)
        });
        let host = host_slot.unwrap();
        let window_id = window.window_id();
        let window_handle: AnyWindowHandle = window.into();
        let mut vcx = VisualTestContext::from_window(window_handle, cx);

        let app_guard = vcx.update(|window, cx| {
            let focus = host.read(cx).focus_handle(cx);
            focus.focus(window, cx);
            runtime.activate_context(window_id, CTX_APP, cx).unwrap()
        });
        let list_guard =
            vcx.update(|_, cx| runtime.activate_context(window_id, CTX_LIST, cx).unwrap());

        vcx.simulate_keystrokes("j k enter");
        vcx.run_until_parked();
        assert_eq!(
            *fired.borrow(),
            vec![
                WindowCommand::List(ListAction::NextTask),
                WindowCommand::List(ListAction::PrevTask),
                WindowCommand::List(ListAction::OpenDetail),
            ]
        );
        fired.borrow_mut().clear();

        let detail_guard = vcx.update(|_, cx| {
            list_guard.deactivate(cx);
            runtime.activate_context(window_id, CTX_DETAIL, cx).unwrap()
        });

        vcx.simulate_keystrokes("j k escape");
        vcx.run_until_parked();
        assert_eq!(
            *fired.borrow(),
            vec![WindowCommand::Detail(DetailAction::BackToList)]
        );
        fired.borrow_mut().clear();

        let list_guard = vcx.update(|_, cx| {
            detail_guard.deactivate(cx);
            runtime.activate_context(window_id, CTX_LIST, cx).unwrap()
        });

        vcx.simulate_keystrokes("g a");
        vcx.run_until_parked();
        assert_eq!(
            *fired.borrow(),
            vec![WindowCommand::App(AppAction::GoActive)]
        );
        fired.borrow_mut().clear();

        vcx.dispatch_keystroke(window_handle, Keystroke::parse("shift-/").unwrap());
        vcx.run_until_parked();
        assert_eq!(
            *fired.borrow(),
            vec![WindowCommand::App(AppAction::ShowLegend)]
        );
        fired.borrow_mut().clear();

        vcx.dispatch_keystroke(
            window_handle,
            Keystroke {
                key: "?".into(),
                modifiers: Modifiers::shift(),
                ..Default::default()
            },
        );
        vcx.run_until_parked();
        assert_eq!(
            *fired.borrow(),
            vec![WindowCommand::App(AppAction::ShowLegend)]
        );
        fired.borrow_mut().clear();

        let _dialog_id = vcx.update(|window, cx| runtime.open_legend_sheet(window, cx));
        vcx.run_until_parked();
        assert!(vcx.read(|cx| runtime.registry.read(cx).is_window_owned(window_id)));

        vcx.simulate_keystrokes("j k x");
        vcx.run_until_parked();
        assert!(fired.borrow().is_empty());

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(!vcx.read(|cx| runtime.registry.read(cx).is_window_owned(window_id)));

        let palette_theme = CadetPalette::dark();
        assert!(
            vcx.update(|window, cx| runtime.open_palette_sheet(
                &palette_theme,
                window,
                cx,
                |_, _| {}
            ))
            .is_some()
        );
        assert!(
            vcx.update(|window, cx| runtime.open_palette_sheet(
                &palette_theme,
                window,
                cx,
                |_, _| {}
            ))
            .is_none()
        );
        vcx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.close_all_dialogs(cx);
            window.draw(cx).clear(cx);
        });
        vcx.executor().advance_clock(Duration::from_millis(500));
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        vcx.run_until_parked();
        assert!(!vcx.read(|cx| runtime.registry.read(cx).is_window_owned(window_id)));

        assert!(
            vcx.update(|window, cx| runtime.open_palette_sheet(
                &palette_theme,
                window,
                cx,
                |_, _| {}
            ))
            .is_some()
        );
        vcx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.close_all_dialogs(cx);
            window.draw(cx).clear(cx);
        });
        vcx.executor().advance_clock(Duration::from_millis(500));
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        vcx.run_until_parked();
        assert!(!vcx.read(|cx| runtime.registry.read(cx).is_window_owned(window_id)));

        vcx.update(|window, cx| {
            let focus = host.read(cx).focus_handle(cx);
            focus.focus(window, cx);
        });
        vcx.simulate_keystrokes("j");
        vcx.run_until_parked();
        assert_eq!(
            *fired.borrow(),
            vec![WindowCommand::List(ListAction::NextTask)]
        );
        fired.borrow_mut().clear();

        vcx.simulate_keystrokes("g");
        vcx.update(|window, cx| {
            let input = host.read(cx).input.clone();
            input.update(cx, |i, cx| i.focus(window, cx));
            runtime.interrupt_pending_chords(window_id, cx);
        });
        vcx.simulate_input("a");
        vcx.simulate_input("jcsx");
        vcx.run_until_parked();
        assert_eq!(
            host.read_with(&vcx, |h, cx| h.input.read(cx).value().to_string()),
            "ajcsx"
        );
        assert!(
            fired.borrow().is_empty(),
            "shortcuts must not fire while typing in Input: {:?}",
            *fired.borrow()
        );
        vcx.dispatch_keystroke(window_handle, Keystroke::parse("cmd-backspace").unwrap());
        vcx.run_until_parked();

        assert!(
            fired.borrow().is_empty(),
            "cmd-backspace must not trigger DeleteTask while Input is focused: {:?}",
            *fired.borrow()
        );
        let value = host.read_with(&vcx, |h, cx| h.input.read(cx).value().to_string());
        assert_eq!(value, "");

        vcx.simulate_input("hello");
        vcx.run_until_parked();
        assert_eq!(
            host.read_with(&vcx, |h, cx| h.input.read(cx).value().to_string()),
            "hello"
        );
        assert!(fired.borrow().is_empty());

        vcx.dispatch_keystroke(
            window_handle,
            Keystroke::parse("shift-cmd-backspace").unwrap(),
        );
        vcx.run_until_parked();
        assert!(
            fired.borrow().is_empty(),
            "shift-cmd-backspace must not trigger DeleteTask while Input is focused: {:?}",
            *fired.borrow()
        );

        vcx.update(|window, cx| {
            let focus = host.read(cx).focus_handle(cx);
            focus.focus(window, cx);
        });
        vcx.dispatch_keystroke(
            window_handle,
            Keystroke::parse("shift-cmd-backspace").unwrap(),
        );
        vcx.run_until_parked();
        assert_eq!(
            *fired.borrow(),
            vec![WindowCommand::List(ListAction::DeleteTask)]
        );
        fired.borrow_mut().clear();

        let detail_guard = vcx.update(|_, cx| {
            list_guard.deactivate(cx);
            runtime.activate_context(window_id, CTX_DETAIL, cx).unwrap()
        });
        vcx.update(|window, cx| {
            let input = host.read(cx).input.clone();
            input.update(cx, |i, cx| i.focus(window, cx));
        });
        vcx.dispatch_keystroke(
            window_handle,
            Keystroke::parse("shift-cmd-backspace").unwrap(),
        );
        vcx.run_until_parked();
        assert!(
            fired.borrow().is_empty(),
            "shift-cmd-backspace must not trigger detail DeleteTask while Input is focused: {:?}",
            *fired.borrow()
        );

        vcx.update(|window, cx| {
            let focus = host.read(cx).focus_handle(cx);
            focus.focus(window, cx);
        });
        vcx.dispatch_keystroke(
            window_handle,
            Keystroke::parse("shift-cmd-backspace").unwrap(),
        );
        vcx.run_until_parked();
        assert_eq!(
            *fired.borrow(),
            vec![WindowCommand::Detail(DetailAction::DeleteTask)]
        );
        fired.borrow_mut().clear();

        let ownership = vcx.update(|window, cx| {
            let input = host.read(cx).input.clone();
            input.update(cx, |i, cx| i.focus(window, cx));
            runtime
                .registry
                .update(cx, |reg, cx| reg.acquire_keyboard_ownership(window_id, cx))
        });
        vcx.dispatch_keystroke(
            window_handle,
            Keystroke::parse("shift-cmd-backspace").unwrap(),
        );
        vcx.run_until_parked();
        assert!(
            fired.borrow().is_empty(),
            "shift-cmd-backspace must not fire while a modal dialog owns the window: {:?}",
            *fired.borrow()
        );
        let detail_delete = ActionRef::new(CTX_DETAIL, DetailAction::DeleteTask.id());
        vcx.update(|window, cx| {
            GpuiShortcutRegistry::dispatch_action(
                &runtime.registry,
                &detail_delete,
                Some(window),
                cx,
            );
        });
        vcx.run_until_parked();
        assert_eq!(
            *fired.borrow(),
            vec![WindowCommand::Detail(DetailAction::DeleteTask)]
        );
        fired.borrow_mut().clear();
        vcx.update(|_, cx| ownership.release(cx));

        let palette_view = vcx
            .update(|window, cx| {
                let input = host.read(cx).input.clone();
                input.update(cx, |i, cx| i.focus(window, cx));
                runtime.open_palette_sheet(&palette_theme, window, cx, |_, _| {})
            })
            .expect("palette sheet should open");
        vcx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(CommandPaletteView::execute_id_on(
                &palette_view,
                &CommandId::Action(detail_delete.clone()),
                window,
                cx,
            ));
        });
        vcx.run_until_parked();
        assert_eq!(
            *fired.borrow(),
            vec![WindowCommand::Detail(DetailAction::DeleteTask)]
        );
        fired.borrow_mut().clear();

        vcx.update(|_, cx| {
            detail_guard.deactivate(cx);
            app_guard.deactivate(cx);
        });
    }

    #[gpui::test]
    fn debounced_save_persists_after_debounce_and_surfaces_save_errors(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let runtime = cx.update(|cx| build_shortcut_registry(dir.path(), false, cx));
        let notices = Rc::new(RefCell::new(Vec::<Option<String>>::new()));
        let notices_cb = Rc::clone(&notices);
        runtime.set_persistence_notice_handler(move |notice, _| {
            notices_cb.borrow_mut().push(notice);
        });

        let action = ActionRef::new(CTX_APP, AppAction::Refresh.id());
        let rebound = Shortcut::parse_ascii("opt+cmd+r").unwrap();
        cx.update(|cx| {
            runtime
                .registry
                .update(cx, |reg, cx| reg.set_shortcuts(&action, vec![rebound], cx))
                .unwrap();
        });
        assert!(!runtime.store_path().exists());

        cx.executor()
            .advance_clock(SAVE_DEBOUNCE_DURATION + Duration::from_millis(20));
        cx.run_until_parked();

        let saved_toml = std::fs::read_to_string(runtime.store_path()).unwrap();
        assert!(saved_toml.contains("refresh"), "toml:\n{saved_toml}");
        assert_eq!(runtime.persistence_notice(), None);
        assert!(notices.borrow().iter().any(|n| n.is_none()));

        let blocked_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(blocked_dir.path().join(SHORTCUTS_FILE)).unwrap();
        let failing_runtime =
            cx.update(|cx| build_shortcut_registry(blocked_dir.path(), false, cx));
        let fail_notice = Rc::new(RefCell::new(None::<String>));
        let fail_cb = Rc::clone(&fail_notice);
        failing_runtime.set_persistence_notice_handler(move |notice, _| {
            *fail_cb.borrow_mut() = notice;
        });
        cx.update(|cx| {
            failing_runtime.registry.update(cx, |reg, cx| {
                reg.set_shortcuts(
                    &action,
                    vec![Shortcut::parse_ascii("opt+cmd+t").unwrap()],
                    cx,
                )
                .unwrap();
                reg.flush_pending_save_now(cx);
            });
        });
        cx.run_until_parked();
        assert!(
            fail_notice
                .borrow()
                .as_deref()
                .is_some_and(|msg| msg.contains("Failed to save shortcuts"))
        );
        assert!(failing_runtime.persistence_notice().is_some());
    }

    #[gpui::test]
    fn settings_window_prevents_double_open_and_syncs_preferences(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let runtime = cx.update(|cx| build_shortcut_registry(dir.path(), false, cx));
        let theme_mode = Rc::new(RefCell::new(ThemeMode::System));
        let hints_seen = Rc::new(RefCell::new(Vec::<bool>::new()));

        let theme_set = Rc::clone(&theme_mode);
        let hints_cb = Rc::clone(&hints_seen);
        let callbacks = SettingsCallbacks {
            data: cx.new(|_| SettingsData::default()),
            set_theme_mode: Rc::new(move |mode, _| *theme_set.borrow_mut() = mode),
            set_hints_enabled: Rc::new(move |enabled, _| hints_cb.borrow_mut().push(enabled)),
            change_list: Rc::new(|_, _| {}),
            source_actions: SourceActions {
                save: Rc::new(|_, _| None),
                remove: Rc::new(|_, _| false),
                refresh: Rc::new(|_, _| {}),
            },
        };

        let controller = cx.update(SettingsWindowController::new);
        cx.update(|cx| {
            controller.open_or_focus(runtime.registry.clone(), callbacks.clone(), None, cx);
            controller.update_data(
                || SettingsData {
                    theme_mode: ThemeMode::Dark,
                    ..SettingsData::default()
                },
                cx,
            );
            controller.open_or_focus(runtime.registry.clone(), callbacks.clone(), None, cx);
        });
        cx.run_until_parked();
        assert_eq!(cx.read(|cx| cx.windows().len()), 1);
        assert_eq!(
            cx.read(|cx| controller
                .active_view()
                .unwrap()
                .read(cx)
                .callbacks
                .data
                .read(cx)
                .theme_mode),
            ThemeMode::Dark
        );
        let first_handle = controller.slot().handle().expect("settings window open");

        cx.update(|cx| {
            controller.open_or_focus(runtime.registry.clone(), callbacks.clone(), None, cx);
        });
        cx.run_until_parked();
        assert_eq!(cx.read(|cx| cx.windows().len()), 1);
        assert_eq!(
            controller.slot().handle().unwrap().window_id(),
            first_handle.window_id()
        );

        cx.update(|cx| {
            first_handle
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
        });
        cx.run_until_parked();
        assert!(controller.slot().handle().is_none());

        let mut settings_slot = None;
        let settings_handle = cx.add_window(|window, cx| {
            let view = cx.new(|cx| {
                SettingsWindow::new(runtime.registry.clone(), callbacks.clone(), window, cx)
            });
            settings_slot = Some(view.clone());
            Root::new(view, window, cx)
        });
        cx.run_until_parked();
        let settings = settings_slot.unwrap();
        let mut vcx = VisualTestContext::from_window(settings_handle.into(), cx);

        vcx.update(|_, cx| {
            settings.update(cx, |this, cx| {
                this.set_theme_mode(ThemeMode::Light, cx);
                this.set_hints_enabled(false, cx);
            });
        });
        vcx.run_until_parked();

        assert_eq!(*theme_mode.borrow(), ThemeMode::Light);
        assert!(!vcx.read(|cx| runtime.registry.read(cx).hints_enabled()));
        assert_eq!(*hints_seen.borrow(), vec![false]);

        vcx.update(|_, cx| {
            runtime
                .registry
                .update(cx, |reg, cx| reg.set_hints_enabled(true, cx));
        });
        vcx.run_until_parked();
        assert_eq!(*hints_seen.borrow(), vec![false, true]);
    }

    #[gpui::test]
    fn desktop_prefs_seeds_hints_write_blocked_skips_sync_and_global_status_formats(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let prefs = DesktopPrefs {
            hints_enabled: false,
            ..DesktopPrefs::default()
        };
        prefs.save_to(dir.path()).unwrap();

        let runtime = cx.update(|cx| build_shortcut_registry(dir.path(), false, cx));
        assert!(!cx.read(|cx| runtime.registry.read(cx).hints_enabled()));

        let blocked_dir = tempfile::tempdir().unwrap();
        std::fs::write(blocked_dir.path().join(SHORTCUTS_FILE), "not valid = [toml").unwrap();
        let blocked_runtime =
            cx.update(|cx| build_shortcut_registry(blocked_dir.path(), false, cx));
        assert!(blocked_runtime.persistence_notice().is_some());

        let hints_seen = Rc::new(RefCell::new(Vec::<bool>::new()));
        let hints_cb = Rc::clone(&hints_seen);
        let callbacks = SettingsCallbacks {
            data: cx.new(|_| SettingsData::default()),
            set_theme_mode: Rc::new(|_, _| {}),
            set_hints_enabled: Rc::new(move |enabled, _| hints_cb.borrow_mut().push(enabled)),
            change_list: Rc::new(|_, _| {}),
            source_actions: SourceActions {
                save: Rc::new(|_, _| None),
                remove: Rc::new(|_, _| false),
                refresh: Rc::new(|_, _| {}),
            },
        };
        let mut settings_slot = None;
        let settings_handle = cx.add_window(|window, cx| {
            let view = cx.new(|cx| {
                SettingsWindow::new(
                    blocked_runtime.registry.clone(),
                    callbacks.clone(),
                    window,
                    cx,
                )
            });
            settings_slot = Some(view.clone());
            Root::new(view, window, cx)
        });
        cx.run_until_parked();
        let settings = settings_slot.unwrap();
        let mut vcx = VisualTestContext::from_window(settings_handle.into(), cx);
        vcx.update(|_, cx| {
            settings.update(cx, |this, cx| {
                this.set_hints_enabled(false, cx);
            });
        });
        vcx.run_until_parked();
        assert!(hints_seen.borrow().is_empty());

        let binding_id = BindingId::new(
            ActionRef::new(CTX_GLOBAL, GlobalAction::QuickCapture.id()),
            0,
        );
        let ok_status = BTreeMap::from([(binding_id.clone(), GlobalBindingStatus::Registered)]);
        assert_eq!(
            cx.read(|cx| format_global_activator_status(&ok_status, runtime.registry.read(cx))),
            None
        );

        let failed_status = BTreeMap::from([(
            binding_id,
            GlobalBindingStatus::Failed(GlobalFailureReason::RegistrationRejected),
        )]);
        let formatted =
            cx.read(|cx| format_global_activator_status(&failed_status, runtime.registry.read(cx)));
        assert_eq!(
            formatted.as_deref(),
            Some("Quick Capture Task: OS rejected global hotkey registration")
        );
    }

    #[test]
    fn command_context_ignores_mismatched_active_detail() {
        let target_uid = cadet_core::TaskUid::generate();
        let other_uid = cadet_core::TaskUid::generate();
        let target = sample_row("p1", target_uid.as_str(), 1, "Target", "todo");
        let other = sample_row("p1", other_uid.as_str(), 2, "Other", "todo");
        let cfg = sample_cfg("");
        let mut model = AppModel::new(PathBuf::from("/tmp/cadet"), ThemeMode::Dark);
        let ws_gen = model.next_workspace_gen();
        model.apply_workspace_snapshot(
            ws_gen,
            crate::service::WorkspaceSnapshot {
                cadet_home: PathBuf::from("/tmp/cadet"),
                default_project: Some("p1".into()),
                global_due_default: None,
                projects: vec![sample_project(
                    "p1",
                    vec![target.clone(), other.clone()],
                    cfg.clone(),
                )],
                ..Default::default()
            },
        );
        let proj = model.project_snapshot("p1").unwrap().project.clone();
        let detail_task = cadet_core::Task {
            uid: other_uid,
            key: other.summary.key.clone(),
            state: other.summary.state.clone(),
            title: other.summary.title.clone(),
            priority: other.summary.priority.clone(),
            due: other.summary.due.clone(),
            tags: other.summary.tags.clone(),
            depends_on: other.summary.depends_on.clone(),
            parent: other.summary.parent.clone(),
            fields: other.summary.fields.clone(),
            created: "2026-08-10T00:00:00Z".parse().unwrap(),
            updated: "2026-08-10T00:00:00Z".parse().unwrap(),
            body: String::new(),
            possible_duplicate_of: None,
            renumbered_from: None,
        };
        model.route = Route::Detail(TaskRef {
            project_id: "p1".into(),
            uid: target.summary.uid.clone(),
            key: target.summary.key.clone(),
        });
        model.active_detail = Some(crate::service::TaskDetailData {
            hierarchy: Default::default(),
            parent_support: Some(true),
            project: proj,
            binding: None,
            token_fingerprint: None,
            outbox_target: None,
            config: cfg,
            task: detail_task,
            dependencies: Vec::new(),
            file_path: None,
            revision: cadet_core::Revision::from_raw("rev"),
            can_undo: false,
        });

        let ctx = CommandContext::from_model(&model, "");
        assert_eq!(
            ctx.focused_task
                .as_ref()
                .map(|t| t.info.task_ref.uid.as_str()),
            Some(target.summary.uid.as_str())
        );
    }

    #[gpui::test]
    fn the_palette_offers_priorities_only_where_the_source_takes_them(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let runtime = cx.update(|cx| build_shortcut_registry(dir.path(), false, cx));
        let read_only = SourceCapabilities::read_only();
        for (capabilities, offered) in [
            (read_only, 0),
            (
                SourceCapabilities {
                    edit_title: true,
                    edit_description: true,
                    ..read_only
                },
                0,
            ),
            (
                SourceCapabilities {
                    edit_priority: true,
                    ..read_only
                },
                2,
            ),
            (SourceCapabilities::full(), 2),
        ] {
            let mut project = sample_project(
                "team/work",
                vec![sample_row("team/work", "u-1", 1, "Task 1", "todo")],
                sample_cfg(""),
            );
            project.project.backend = BackendKind::Remote;
            project.remote = Some(crate::remote::RemoteState {
                queue: crate::service::TaskQueue::default(),
                outbox_target: None,
                names: cadet_sources::ProjectNames::default(),
                synced_ms: Some(1),
                listed: true,
                storage: None,
                access: cadet_sources::ProjectAccess::Listed,
                capabilities,
                binding: None,
                token_fingerprint: None,
                problem: None,
            });
            let mut model = AppModel::new(dir.path().to_path_buf(), ThemeMode::Dark);
            model.snapshot.projects.push(project);
            model.select(TaskRef {
                project_id: "team/work".into(),
                uid: "u-1".into(),
                key: TaskKey::new("PRJ", 1),
            });
            runtime.set_command_source(move |query, _| CommandContext::from_model(&model, query));
            let commands = cx.read(|cx| runtime.command_provider.commands("", cx));
            let priorities = commands
                .iter()
                .filter(|cmd| {
                    matches!(
                        &cmd.id,
                        CommandId::Custom { command_id, .. }
                            if command_id.starts_with("priority:team/work/u-1:")
                    )
                })
                .count();
            assert_eq!(priorities, offered, "{capabilities:?}");
        }
    }

    #[gpui::test]
    fn command_handler_does_not_retain_replaced_registry_and_declines_stale_delete_gate(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();

        let first = cx.update(|cx| build_shortcut_registry(dir1.path(), false, cx));
        let weak_first = first.registry.downgrade();
        cx.update(|cx| {
            first.set_command_handler(|_, _, _| {}, cx);
        });

        let second = cx.update(|cx| build_shortcut_registry(dir2.path(), false, cx));
        drop(first);
        cx.update(|_| {});
        cx.run_until_parked();

        assert!(
            weak_first.upgrade().is_none(),
            "set_command_handler must not keep a replaced registry alive"
        );

        let window_handle = cx.add_window(|window, cx| {
            let root = cx.new(|cx| {
                let focus_handle = cx.focus_handle();
                let input = cx.new(|cx| InputState::new(window, cx));
                TestHostView {
                    registry: second.registry.clone(),
                    focus_handle,
                    input,
                }
            });
            Root::new(root, window, cx)
        });
        let mut vcx = VisualTestContext::from_window(window_handle.into(), cx);
        let blocked =
            vcx.update(|window, cx| block_delete_in_text_input(&weak_first, Some(window), cx));
        assert!(blocked);
    }

    #[gpui::test]
    fn command_provider_shows_terminal_completion_labels_for_single_multi_and_empty_workflows(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let runtime = cx.update(|cx| build_shortcut_registry(dir.path(), false, cx));

        let palette_done_label = |workflow: &str, state: &str| {
            let cfg = ProjectConfig::parse(&format!(
                "[project]\nid = \"p\"\nname = \"Proj\"\nprefix = \"PRJ\"\n[workflow]\n{workflow}\n"
            ))
            .unwrap();
            let mut model = AppModel::new(dir.path().to_path_buf(), ThemeMode::Dark);
            let mut row = sample_row("p", "u-1", 1, "Task 1", state);
            row.is_terminal = cfg.workflow.terminal.iter().any(|s| s == state);
            model
                .snapshot
                .projects
                .push(sample_project("p", vec![row], cfg));
            model.select(TaskRef {
                project_id: "p".into(),
                uid: "u-1".into(),
                key: TaskKey::new("PRJ", 1),
            });
            runtime.set_command_source(move |query, _| CommandContext::from_model(&model, query));
            cx.read(|cx| {
                runtime
                    .command_provider
                    .commands("", cx)
                    .into_iter()
                    .find(|cmd| {
                        matches!(
                            &cmd.id,
                            CommandId::Custom { command_id, .. } if command_id == "done:p/u-1"
                        )
                    })
                    .map(|cmd| cmd.display_name)
            })
        };

        assert_eq!(
            palette_done_label(
                "states = [\"open\", \"shipped\", \"done\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"done\"]",
                "open",
            )
            .as_deref(),
            Some("Mark PRJ-1 Done (done)")
        );
        assert_eq!(
            palette_done_label(
                "states = [\"open\", \"closed\"]\ninitial = \"open\"\nterminal = [\"closed\"]",
                "open",
            )
            .as_deref(),
            Some("Mark PRJ-1 Done (closed)")
        );
        assert_eq!(
            palette_done_label(
                "states = [\"open\", \"shipped\", \"wontfix\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]",
                "open",
            )
            .as_deref(),
            Some("Mark PRJ-1 Done…")
        );
        assert_eq!(
            palette_done_label(
                "states = [\"todo\", \"doing\", \"shipped\", \"wontfix\"]\ninitial = \"todo\"\nterminal = [\"shipped\", \"wontfix\"]\n[workflow.transitions]\ntodo = [\"doing\"]\ndoing = [\"shipped\", \"wontfix\"]",
                "todo",
            ),
            None
        );
        assert_eq!(
            palette_done_label(
                "states = [\"open\", \"active\"]\ninitial = \"open\"\nterminal = []",
                "open",
            ),
            None
        );
    }

    #[gpui::test]
    fn delete_shortcut_fires_on_cadet_control_while_text_inputs_stay_gated(
        cx: &mut TestAppContext,
    ) {
        struct ControlAndInputHost {
            registry: Entity<GpuiShortcutRegistry>,
            host_focus: FocusHandle,
            control_focus: FocusHandle,
            input: Entity<InputState>,
        }

        impl Render for ControlAndInputHost {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let content = v_flex()
                    .size_full()
                    .track_focus(&self.host_focus)
                    .child(
                        div()
                            .id("test-cadet-control")
                            .key_context(crate::views::a11y::CADET_CONTROL_CONTEXT)
                            .track_focus(&self.control_focus),
                    )
                    .child(Input::new(&self.input));
                ShortcutHost::new(self.registry.clone(), content)
            }
        }

        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let runtime = cx.update(|cx| build_shortcut_registry(dir.path(), false, cx));
        let fired = Rc::new(RefCell::new(Vec::<WindowCommand>::new()));
        let fired_cb = Rc::clone(&fired);
        cx.update(|cx| {
            runtime.set_command_handler(
                move |cmd, _, _| {
                    fired_cb.borrow_mut().push(cmd);
                },
                cx,
            );
        });

        let mut host_slot = None;
        let window = cx.add_window(|window, cx| {
            let host = cx.new(|cx| ControlAndInputHost {
                registry: runtime.registry.clone(),
                host_focus: cx.focus_handle(),
                control_focus: cx.focus_handle().tab_stop(true),
                input: cx.new(|cx| InputState::new(window, cx)),
            });
            host_slot = Some(host.clone());
            Root::new(host, window, cx)
        });
        let host = host_slot.unwrap();
        let window_id = window.window_id();
        let window_handle: AnyWindowHandle = window.into();
        let mut vcx = VisualTestContext::from_window(window_handle, cx);

        let app_guard =
            vcx.update(|_, cx| runtime.activate_context(window_id, CTX_APP, cx).unwrap());
        let list_guard =
            vcx.update(|_, cx| runtime.activate_context(window_id, CTX_LIST, cx).unwrap());

        vcx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            let control = host.read(cx).control_focus.clone();
            control.focus(window, cx);
        });
        vcx.simulate_keystrokes("j");
        vcx.run_until_parked();
        assert!(
            fired.borrow().is_empty(),
            "plain single-key shortcuts must stay gated on CadetControl"
        );

        vcx.dispatch_keystroke(
            window_handle,
            Keystroke::parse("shift-cmd-backspace").unwrap(),
        );
        vcx.run_until_parked();
        assert_eq!(
            *fired.borrow(),
            vec![WindowCommand::List(ListAction::DeleteTask)]
        );
        fired.borrow_mut().clear();

        let detail_guard = vcx.update(|_, cx| {
            list_guard.deactivate(cx);
            runtime.activate_context(window_id, CTX_DETAIL, cx).unwrap()
        });
        vcx.dispatch_keystroke(
            window_handle,
            Keystroke::parse("shift-cmd-backspace").unwrap(),
        );
        vcx.run_until_parked();
        assert_eq!(
            *fired.borrow(),
            vec![WindowCommand::Detail(DetailAction::DeleteTask)]
        );
        fired.borrow_mut().clear();

        vcx.update(|window, cx| {
            let input = host.read(cx).input.clone();
            input.update(cx, |i, cx| i.focus(window, cx));
        });
        vcx.dispatch_keystroke(
            window_handle,
            Keystroke::parse("shift-cmd-backspace").unwrap(),
        );
        vcx.run_until_parked();
        assert!(
            fired.borrow().is_empty(),
            "shift-cmd-backspace must remain blocked in real text Input"
        );

        vcx.update(|_, cx| {
            detail_guard.deactivate(cx);
            app_guard.deactivate(cx);
        });
    }

    #[gpui::test]
    fn remote_undo_command_uses_remote_copy_and_hides_when_offline_or_queued(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let runtime = cx.update(|cx| build_shortcut_registry(dir.path(), false, cx));
        let cfg = sample_cfg("");
        let mut proj = sample_project("team/work", Vec::new(), cfg);
        proj.project.backend = BackendKind::Remote;
        proj.project.path = None;
        proj.project.url = Some("http://127.0.0.1:7485".into());
        proj.project.remote_project = Some("work".into());
        proj.project.source = Some("team".into());
        let alice_target =
            cadet_sources::outbox::target_for_identity(&proj.project, Some("alice")).unwrap();
        proj.can_undo = true;
        proj.remote = Some(crate::remote::RemoteState {
            queue: crate::service::TaskQueue::test_ready(alice_target.clone()),
            outbox_target: Some(alice_target.clone()),
            names: cadet_sources::ProjectNames::default(),
            synced_ms: Some(1),
            listed: true,
            storage: None,
            access: cadet_sources::ProjectAccess::Listed,
            capabilities: cadet_core::SourceCapabilities::full(),
            binding: None,
            token_fingerprint: None,
            problem: None,
        });

        let mut model = AppModel::new(dir.path().to_path_buf(), ThemeMode::Dark);
        model.snapshot.projects.push(proj);
        model.nav = crate::state::NavTarget::Project("team/work".into());

        let online = model.clone();
        runtime.set_command_source(move |query, _| CommandContext::from_model(&online, query));
        let commands = cx.read(|cx| runtime.command_provider.commands("", cx));
        let undo_cmd = commands
            .iter()
            .find(|cmd| {
                matches!(
                    &cmd.id,
                    CommandId::Custom { command_id, .. } if command_id == "undo:team/work"
                )
            })
            .expect("remote undo command");
        assert_eq!(
            undo_cmd.display_name,
            "Undo Your Last Remote Change in Proj · team"
        );
        assert_eq!(
            undo_cmd.subtitle.as_deref(),
            Some("Remote undo · team/work")
        );

        model.snapshot.projects[0].remote.as_mut().unwrap().problem =
            Some(crate::remote::RemoteProblem::new(
                crate::remote::ProblemKind::Unreachable,
                "connection refused",
            ));
        assert!(model.edit_block("team/work").is_none());
        assert!(model.undo_block("team/work").is_some());
        let offline = model.clone();
        runtime.set_command_source(move |query, _| CommandContext::from_model(&offline, query));
        assert!(!CommandContext::from_model(&model, "").projects[0].can_undo);
        let offline_commands = cx.read(|cx| runtime.command_provider.commands("", cx));
        assert!(!offline_commands.iter().any(|cmd| matches!(
            &cmd.id,
            CommandId::Custom { command_id, .. } if command_id == "undo:team/work"
        )));

        model.snapshot.projects[0].remote.as_mut().unwrap().problem = None;
        let queue = cadet_app::outbox::Outbox::open(dir.path()).unwrap();
        queue
            .enqueue(
                &alice_target,
                cadet_app::outbox::TaskChange::create(cadet_core::Task {
                    uid: cadet_core::TaskUid::generate(),
                    key: cadet_core::TaskKey::new("WRK", 0),
                    title: "Queued edit".into(),
                    state: "todo".into(),
                    created: jiff::Timestamp::UNIX_EPOCH,
                    updated: jiff::Timestamp::UNIX_EPOCH,
                    due: None,
                    priority: cadet_core::Priority::Normal,
                    tags: Vec::new(),
                    renumbered_from: None,
                    possible_duplicate_of: None,
                    depends_on: Vec::new(),
                    parent: None,
                    fields: Default::default(),
                    body: String::new(),
                }),
            )
            .unwrap();
        model.sync_status.waiting = std::sync::Arc::from(queue.waiting_changes().unwrap());
        assert!(model.undo_block("team/work").is_some());
        assert!(!CommandContext::from_model(&model, "").projects[0].can_undo);
    }
}
