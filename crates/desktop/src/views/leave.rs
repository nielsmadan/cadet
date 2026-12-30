use std::rc::Rc;

use gpui::{
    App, AppContext as _, Context, Div, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Role, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{h_flex, v_flex};
use gpui_shortcutkit::GpuiShortcutRegistry;

use crate::theme::CadetPalette;
use crate::views::a11y::{
    accessible_button, accessible_heading, accessible_label_node, accessible_primary_button,
    live_alert, live_status,
};
use crate::views::glyphs::kbd_hint;
use crate::views::triage::{CloseDialogFn, DismissDialogFn, OwnedDialogSpec, open_owned_dialog};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Leave {
    NewTask,
    CloseWindow,
    Quit,
}

impl Leave {
    fn title(self) -> &'static str {
        match self {
            Self::NewTask => "New Task",
            Self::CloseWindow => "Close Window",
            Self::Quit => "Quit Cadet",
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::NewTask | Self::CloseWindow => "Close",
            Self::Quit => "Quit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaveStep {
    Unsaved,
    // `waiting` changes are not on their way yet; `sent` ones have no answer yet.
    Waiting { waiting: usize, sent: usize },
    Failed { reason: String, text_kept: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaveAnswer {
    Save,
    Stay,
    LeaveAnyway,
}

impl LeaveStep {
    pub fn headline(&self, how: Leave) -> &'static str {
        match self {
            Self::Unsaved if how == Leave::NewTask => "Create this task first?",
            Self::Unsaved => "Save your changes first?",
            Self::Waiting { .. } => "Waiting for your last changes to be saved",
            Self::Failed { .. } => "Not everything was saved",
        }
    }

    pub fn details(&self, how: Leave) -> Vec<String> {
        let changes = |n: usize| match n {
            1 => "1 change".to_string(),
            n => format!("{n} changes"),
        };
        let verb = how.verb();
        match self {
            Self::Unsaved if how == Leave::NewTask => {
                vec!["What you typed here is lost when the form closes.".into()]
            }
            Self::Unsaved => vec!["Text you typed is not saved yet.".into()],
            Self::Waiting { waiting, sent } => {
                let is_are = |n: usize| if n == 1 { "is" } else { "are" };
                let waiting = (*waiting > 0).then(|| {
                    format!(
                        "{} {} not sent yet. “{verb} Anyway” drops {}.",
                        changes(*waiting),
                        is_are(*waiting),
                        if *waiting == 1 { "it" } else { "them" },
                    )
                });
                let sent = (*sent > 0).then(|| {
                    format!(
                        "{} {} on the way without an answer, and may or may not have been saved.",
                        changes(*sent),
                        is_are(*sent),
                    )
                });
                let after = match how {
                    Leave::NewTask | Leave::CloseWindow => {
                        "The window closes by itself when this is done."
                    }
                    Leave::Quit => "Cadet quits by itself when this is done.",
                };
                waiting
                    .into_iter()
                    .chain(sent)
                    .chain([after.to_string()])
                    .collect()
            }
            Self::Failed { reason, text_kept } => {
                let kept = text_kept.then(|| "Your text is still in the window.".to_string());
                [reason.clone()].into_iter().chain(kept).collect()
            }
        }
    }

    fn primary(&self, how: Leave) -> Option<(&'static str, LeaveAnswer)> {
        match self {
            Self::Unsaved if how == Leave::NewTask => Some(("Create Task", LeaveAnswer::Save)),
            Self::Unsaved => Some(("Save", LeaveAnswer::Save)),
            Self::Waiting { .. } => None,
            Self::Failed { .. } => Some(("Go Back", LeaveAnswer::Stay)),
        }
    }

    fn leave_label(&self, how: Leave) -> String {
        match self {
            Self::Unsaved if how == Leave::NewTask => "Discard".into(),
            Self::Unsaved => "Don’t Save".into(),
            _ => format!("{} Anyway", how.verb()),
        }
    }
}

type AnswerFn = Rc<dyn Fn(LeaveAnswer, &mut Window, &mut App)>;

pub struct LeaveDialog {
    how: Leave,
    step: LeaveStep,
    palette: CadetPalette,
    on_answer: AnswerFn,
    focus_handle: FocusHandle,
    refocus: bool,
}

// `on_dismiss` runs however the dialog closes, `on_answer` only for a button or its key.
pub fn open_leave_dialog(
    registry: Entity<GpuiShortcutRegistry>,
    palette: CadetPalette,
    (how, step): (Leave, LeaveStep),
    on_answer: impl Fn(LeaveAnswer, &mut Window, &mut App) + 'static,
    on_dismiss: DismissDialogFn,
    window: &mut Window,
    cx: &mut App,
) -> (Entity<LeaveDialog>, CloseDialogFn) {
    let view = cx.new(|cx| LeaveDialog {
        how,
        step,
        palette,
        on_answer: Rc::new(on_answer),
        focus_handle: cx.focus_handle(),
        refocus: false,
    });
    let (focus_view, body_view) = (view.clone(), view.clone());
    let (_, close) = open_owned_dialog(
        registry,
        OwnedDialogSpec {
            title: how.title().into(),
            width: 440.,
            initial_focus: Rc::new(move |window, cx| focus_view.focus_handle(cx).focus(window, cx)),
            body: Rc::new(move |_, _| div().w_full().child(body_view.clone()).into_any_element()),
            on_dismiss: Some(on_dismiss),
        },
        window,
        cx,
    );
    (view, close)
}

impl LeaveDialog {
    pub fn how(&self) -> Leave {
        self.how
    }

    pub fn step(&self) -> &LeaveStep {
        &self.step
    }

    pub fn set_step(&mut self, step: LeaveStep, cx: &mut Context<Self>) {
        if self.step != step {
            if std::mem::discriminant(&self.step) != std::mem::discriminant(&step) {
                self.refocus = true;
            }
            self.step = step;
            cx.notify();
        }
    }

    // Deferred, because the answer changes or closes the dialog that is still handling it.
    fn answer(&self, answer: LeaveAnswer, window: &mut Window, cx: &mut Context<Self>) {
        let on_answer = Rc::clone(&self.on_answer);
        window.defer(cx, move |window, cx| on_answer(answer, window, cx));
    }

    fn render_button(
        &self,
        id: &'static str,
        label: String,
        keys: &str,
        answer: LeaveAnswer,
        is_primary: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let weak = cx.weak_entity();
        dialog_button(
            id,
            label,
            keys,
            is_primary,
            &self.palette,
            move |window, cx| {
                let _ = weak.update(cx, |this, cx| this.answer(answer, window, cx));
            },
        )
    }
}

fn aria_shortcut_for_hint(keys: &str) -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    match keys {
        "⌘D" => Some("Meta+D"),
        "esc" => Some("Escape"),
        "↩" => Some("Enter"),
        "⌘↩" => Some("Meta+Enter"),
        _ => None,
    }
    #[cfg(not(target_os = "macos"))]
    match keys {
        "⌘D" => Some("Control+D"),
        "esc" => Some("Escape"),
        "↩" => Some("Enter"),
        "⌘↩" => Some("Control+Enter"),
        _ => None,
    }
}

pub(crate) fn dialog_button(
    id: &'static str,
    label: impl Into<SharedString>,
    keys: &str,
    is_primary: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let label = label.into();
    let (background, border, text, hover) = if is_primary {
        (
            palette.accent,
            palette.accent,
            palette.accent_foreground,
            palette.accent_hover,
        )
    } else {
        (
            palette.surface_elevated,
            palette.border,
            palette.text_secondary,
            palette.surface_hover,
        )
    };
    let base = h_flex().id(id).debug_selector(move || id.into());
    let btn = if is_primary {
        accessible_primary_button(base, label.clone(), true, palette, on_click)
    } else {
        accessible_button(base, label.clone(), true, palette, on_click)
    };
    btn.when_some(aria_shortcut_for_hint(keys), |el, shortcut| {
        el.aria_keyshortcuts(shortcut)
    })
    .h(px(28.))
    .px(px(10.))
    .gap(px(6.))
    .items_center()
    .rounded(px(5.))
    .border_1()
    .border_color(border)
    .bg(background)
    .hover(move |s| s.bg(hover))
    .text_size(px(12.))
    .text_color(text)
    .when(is_primary, |el| el.font_weight(FontWeight::MEDIUM))
    .child(label)
    .child(kbd_hint(keys, palette))
}

impl Focusable for LeaveDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for LeaveDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.refocus {
            self.refocus = false;
            self.focus_handle.focus(window, cx);
        }
        let palette = self.palette;
        let primary = self.step.primary(self.how);
        let goes_back = primary.is_some_and(|(_, answer)| answer == LeaveAnswer::Stay);

        v_flex()
            .id("leave-dialog")
            .role(Role::Group)
            .aria_label(self.step.headline(self.how))
            .track_focus(&self.focus_handle)
            .w_full()
            .p(px(16.))
            .gap(px(12.))
            .on_key_down(
                cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    let keystroke = &event.keystroke;
                    let answer = match keystroke.key.as_str() {
                        "enter"
                            if !keystroke.modifiers.modified()
                                && this.focus_handle.is_focused(window)
                                && !window.default_prevented() =>
                        {
                            primary.map(|(_, answer)| answer)
                        }
                        "escape" if !keystroke.modifiers.modified() => Some(LeaveAnswer::Stay),
                        "d" if keystroke.modifiers.secondary(cx) => Some(LeaveAnswer::LeaveAnyway),
                        _ => None,
                    };
                    if let Some(answer) = answer {
                        this.answer(answer, window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .child(
                v_flex()
                    .gap(px(6.))
                    .child(match &self.step {
                        LeaveStep::Unsaved => accessible_heading(
                            "leave-dialog-unsaved-headline",
                            2,
                            self.step.headline(self.how),
                        )
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_primary)
                        .into_any_element(),
                        LeaveStep::Waiting { .. } => live_status(
                            "leave-dialog-waiting-headline",
                            self.step.headline(self.how),
                        )
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_primary)
                        .into_any_element(),
                        LeaveStep::Failed { .. } => {
                            live_alert("leave-dialog-failed-headline", self.step.headline(self.how))
                                .text_size(px(13.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.text_primary)
                                .into_any_element()
                        }
                    })
                    .children(self.step.details(self.how).into_iter().enumerate().map(
                        |(idx, line)| {
                            accessible_label_node(format!("leave-dialog-detail-{idx}"), line)
                                .text_size(px(12.))
                                .text_color(palette.text_secondary)
                        },
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap(px(8.))
                    .child(self.render_button(
                        "leave-anyway-btn",
                        self.step.leave_label(self.how),
                        "⌘D",
                        LeaveAnswer::LeaveAnyway,
                        false,
                        cx,
                    ))
                    .when(!goes_back, |el| {
                        el.child(self.render_button(
                            "leave-stay-btn",
                            "Cancel".into(),
                            "esc",
                            LeaveAnswer::Stay,
                            false,
                            cx,
                        ))
                    })
                    .when_some(primary, |el, (label, answer)| {
                        el.child(self.render_button(
                            "leave-primary-btn",
                            label.into(),
                            "↩",
                            answer,
                            true,
                            cx,
                        ))
                    }),
            )
    }
}
