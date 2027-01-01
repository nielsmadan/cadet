use std::collections::BTreeMap;
use std::rc::Rc;

use cadet_app::{UndoEffect, UndoneChange, UndoneTask};
use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, Role,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use gpui_component::{h_flex, v_flex};
use gpui_shortcutkit::GpuiShortcutRegistry;

use crate::service::{UndoOutcome, UndoQuestion};
use crate::theme::CadetPalette;
use crate::views::a11y::{accessible_heading, accessible_label_node, live_alert};
use crate::views::leave::dialog_button;
use crate::views::triage::{CloseDialogFn, DismissDialogFn, OwnedDialogSpec, open_owned_dialog};

const LONGEST_VALUE: usize = 40;
const MOST_TASKS: usize = 3;

fn joined(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [one] => one.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

fn effect_on(task: &UndoneTask, field_labels: &BTreeMap<String, String>) -> String {
    let name = format!("{} “{}”", task.key, task.title);
    let UndoEffect::Changed { values, body } = &task.effect else {
        return match task.effect {
            UndoEffect::Removed => format!("{name} is removed again"),
            _ => format!("{name} is back"),
        };
    };
    let title_changed_to_shown = values
        .iter()
        .any(|(field, value)| field == "title" && value == &task.title);
    let subject = if title_changed_to_shown {
        task.key.to_string()
    } else {
        name
    };
    let values = values.iter().map(|(field, value)| {
        let field = field_labels
            .get(field)
            .map_or(field.as_str(), String::as_str);
        match value.as_str() {
            "" => format!("no {field}"),
            value if value.contains('\n') || value.chars().count() > LONGEST_VALUE => {
                format!("its earlier {field}")
            }
            value => format!("{field} “{value}”"),
        }
    });
    let text = body.then(|| "its earlier text".to_string());
    let parts: Vec<String> = values.chain(text).collect();
    match parts.as_slice() {
        [] => format!("{subject} stays as it is"),
        parts => format!("{subject} has {} again", joined(parts)),
    }
}

fn effects(change: &UndoneChange, field_labels: &BTreeMap<String, String>) -> Vec<String> {
    let left = change.tasks.len().saturating_sub(MOST_TASKS);
    let more = (left > 0).then(|| match left {
        1 => "1 more task goes back too".to_string(),
        left => format!("{left} more tasks go back too"),
    });
    let shown = change
        .tasks
        .iter()
        .take(MOST_TASKS)
        .map(|task| effect_on(task, field_labels));
    shown.chain(more).collect()
}

fn recorded(change: &UndoneChange) -> String {
    let at = change.at.to_zoned_datetime(jiff::tz::TimeZone::system());
    format!(
        "“{}”, {}",
        change.changes.join("; "),
        at.strftime("%Y-%m-%d %H:%M:%S")
    )
}

pub fn undone_message(outcome: &UndoOutcome) -> String {
    let suffix = if outcome.confirmed_after_lost_reply {
        " (confirmed after lost reply)"
    } else {
        ""
    };
    let done = format!(
        "Took back “{}”{suffix}. {}.",
        outcome.change.changes.join("; "),
        effects(&outcome.change, &outcome.field_labels).join(". ")
    );
    match &outcome.not_refreshed {
        Some(reason) => format!("{done} The list could not be refreshed: {reason}"),
        None => done,
    }
}

impl UndoQuestion {
    pub fn headline(&self) -> String {
        if self.remote.is_some() {
            return format!(
                "Take back your last remote change in {}?",
                self.project_name
            );
        }
        match &self.refusal {
            Some(_) => format!("Undo in {} would not be clean", self.project_name),
            None => format!("Take back the last change in {}?", self.project_name),
        }
    }

    pub fn details(&self) -> Vec<String> {
        if let Some(remote) = &self.remote {
            let signed_in = format!("Signed in as {}.", remote.actor_id);
            let change = format!("The change: {}.", recorded(&self.change));
            let after = format!(
                "Afterwards: {}.",
                effects(&self.change, &self.field_labels).join(". ")
            );
            return vec![signed_in, change, after];
        }
        let origin = (self.refusal.is_none() && !self.made_here).then(|| {
            "It was made outside this app, or before the app was last opened.".to_string()
        });
        let reason = self.refusal.as_ref().map(|reason| {
            let reason = reason.trim_end_matches(" — nothing was changed");
            format!("Reason: {reason}.")
        });
        let lost = self.refusal.as_ref().map(|_| {
            if self.change.overwrites.is_empty() {
                "No other text is lost.".to_string()
            } else {
                format!(
                    "What anyone changed in {} since then is lost.",
                    joined(&self.change.overwrites)
                )
            }
        });
        let lead = match self.refusal {
            Some(_) => "“Take Back Anyway” takes back",
            None => "The change:",
        };
        let change = format!("{lead} {}.", recorded(&self.change));
        let after = format!(
            "Afterwards: {}.",
            effects(&self.change, &self.field_labels).join(". ")
        );
        reason
            .into_iter()
            .chain(origin)
            .chain([change, after])
            .chain(lost)
            .collect()
    }

    fn confirm_label(&self) -> &'static str {
        if self.remote.is_some() {
            return "Take Back";
        }
        match self.refusal {
            Some(_) => "Take Back Anyway",
            None => "Take Back",
        }
    }
}

type AnswerFn = Rc<dyn Fn(bool, &mut Window, &mut App)>;

pub struct UndoDialog {
    question: UndoQuestion,
    palette: CadetPalette,
    on_answer: AnswerFn,
    focus_handle: FocusHandle,
}

// `on_dismiss` runs however the dialog closes, `on_answer` only for a button or its key.
pub fn open_undo_dialog(
    registry: Entity<GpuiShortcutRegistry>,
    palette: CadetPalette,
    question: UndoQuestion,
    on_answer: impl Fn(bool, &mut Window, &mut App) + 'static,
    on_dismiss: DismissDialogFn,
    window: &mut Window,
    cx: &mut App,
) -> (Entity<UndoDialog>, CloseDialogFn) {
    let view = cx.new(|cx| UndoDialog {
        question,
        palette,
        on_answer: Rc::new(on_answer),
        focus_handle: cx.focus_handle(),
    });
    let (focus_view, body_view) = (view.clone(), view.clone());
    let (_, close) = open_owned_dialog(
        registry,
        OwnedDialogSpec {
            title: "Undo".into(),
            width: 460.,
            initial_focus: Rc::new(move |window, cx| focus_view.focus_handle(cx).focus(window, cx)),
            body: Rc::new(move |_, _| div().w_full().child(body_view.clone()).into_any_element()),
            on_dismiss: Some(on_dismiss),
        },
        window,
        cx,
    );
    (view, close)
}

impl UndoDialog {
    pub fn question(&self) -> &UndoQuestion {
        &self.question
    }

    // Deferred, because the answer closes the dialog that is still handling it.
    fn answer(&self, take_back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let on_answer = Rc::clone(&self.on_answer);
        window.defer(cx, move |window, cx| on_answer(take_back, window, cx));
    }
}

impl Focusable for UndoDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for UndoDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let confirm = self.question.confirm_label();
        let has_refusal = self.question.refusal.is_some();
        let weak_confirm = cx.weak_entity();
        let weak_cancel = cx.weak_entity();
        v_flex()
            .id("undo-dialog")
            .role(Role::Group)
            .aria_label(self.question.headline())
            .track_focus(&self.focus_handle)
            .w_full()
            .p(px(16.))
            .gap(px(12.))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let keystroke = &event.keystroke;
                let take_back = match keystroke.key.as_str() {
                    "enter" if keystroke.modifiers.secondary(cx) => true,
                    "enter"
                        if !keystroke.modifiers.modified()
                            && this.focus_handle.is_focused(window)
                            && !window.default_prevented() =>
                    {
                        false
                    }
                    "escape" if !keystroke.modifiers.modified() => false,
                    _ => return,
                };
                this.answer(take_back, window, cx);
                cx.stop_propagation();
            }))
            .child(
                v_flex()
                    .gap(px(6.))
                    .child(
                        accessible_heading("undo-dialog-headline", 2, self.question.headline())
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_primary),
                    )
                    .children(self.question.details().into_iter().enumerate().map(
                        |(idx, line)| {
                            if idx == 0 && has_refusal {
                                live_alert("undo-dialog-refusal", line)
                                    .text_size(px(12.))
                                    .text_color(palette.text_secondary)
                                    .into_any_element()
                            } else {
                                accessible_label_node(format!("undo-dialog-detail-{idx}"), line)
                                    .text_size(px(12.))
                                    .text_color(palette.text_secondary)
                                    .into_any_element()
                            }
                        },
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap(px(8.))
                    .child(dialog_button(
                        "undo-confirm-btn",
                        confirm,
                        "⌘↩",
                        false,
                        &palette,
                        move |window, cx| {
                            let _ = weak_confirm.update(cx, |this, cx| {
                                this.answer(true, window, cx);
                            });
                        },
                    ))
                    .child(dialog_button(
                        "undo-cancel-btn",
                        "Cancel",
                        "↩",
                        true,
                        &palette,
                        move |window, cx| {
                            let _ = weak_cancel.update(cx, |this, cx| {
                                this.answer(false, window, cx);
                            });
                        },
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(number: u32, effect: UndoEffect) -> UndoneTask {
        UndoneTask {
            key: cadet_core::TaskKey::new("T".to_string(), number),
            title: format!("task {number}"),
            effect,
        }
    }

    #[test]
    fn a_change_to_many_tasks_names_the_first_and_counts_the_rest() {
        let change = UndoneChange {
            id: "1234567".into(),
            at: jiff::Timestamp::UNIX_EPOCH,
            changes: vec!["done 5 task(s)".into()],
            keys: Vec::new(),
            tasks: vec![
                task(1, UndoEffect::Restored),
                task(
                    2,
                    UndoEffect::Changed {
                        values: vec![
                            ("due".into(), String::new()),
                            ("owner".into(), "kim".into()),
                            ("title".into(), "x".repeat(60)),
                        ],
                        body: true,
                    },
                ),
                task(3, UndoEffect::Removed),
                task(4, UndoEffect::Removed),
                task(5, UndoEffect::Removed),
            ],
            overwrites: Vec::new(),
            newer_version: 0,
        };
        assert_eq!(
            effects(&change, &BTreeMap::new()),
            [
                "T-1 “task 1” is back",
                "T-2 “task 2” has no due, owner “kim”, its earlier title and its earlier text again",
                "T-3 “task 3” is removed again",
                "2 more tasks go back too",
            ]
        );
    }

    #[test]
    fn remote_undo_question_shows_actor_and_never_uses_force_label() {
        let change = UndoneChange {
            id: "0123456789abcdef".into(),
            at: jiff::Timestamp::UNIX_EPOCH,
            changes: vec!["update T-1".into()],
            keys: vec![cadet_core::TaskKey::new("T".to_string(), 1)],
            tasks: vec![task(1, UndoEffect::Removed)],
            overwrites: Vec::new(),
            newer_version: 0,
        };
        let question = UndoQuestion {
            project_name: "Team Work".into(),
            change: change.clone(),
            made_here: false,
            refusal: None,
            remote: Some(crate::service::RemoteUndoBinding {
                local_project_id: "team/work".into(),
                server_url: "http://127.0.0.1:8080".into(),
                remote_project_id: "work".into(),
                actor_id: "alice".into(),
                binding: None,
                outbox_target: None,
                token_fingerprint: None,
                command_id: cadet_core::TaskUid::generate(),
                op_id: "0123456789abcdef".into(),
                preview_token: "fedcba9876543210".into(),
            }),
            field_labels: BTreeMap::new(),
        };
        assert_eq!(
            question.headline(),
            "Take back your last remote change in Team Work?"
        );
        assert_eq!(question.confirm_label(), "Take Back");
        let details = question.details();
        assert_eq!(details[0], "Signed in as alice.");
        assert!(details[1].starts_with("The change: "));
        assert_eq!(details[2], "Afterwards: T-1 “task 1” is removed again.");
    }

    #[test]
    fn undone_message_includes_lost_reply_notice_when_confirmed_after_lost_reply() {
        let change = UndoneChange {
            id: "0123456789abcdef".into(),
            at: jiff::Timestamp::UNIX_EPOCH,
            changes: vec!["update T-1".into()],
            keys: vec![cadet_core::TaskKey::new("T".to_string(), 1)],
            tasks: vec![task(1, UndoEffect::Removed)],
            overwrites: Vec::new(),
            newer_version: 0,
        };
        let snapshot = crate::service::error_snapshot(
            &cadet_registry::Project {
                id: "team/work".into(),
                path: None,
                place: None,
                backend: cadet_registry::BackendKind::Remote,
                url: Some("http://127.0.0.1:8080".into()),
                remote_project: Some("work".into()),
                token_env: None,
                source: Some("team".into()),
                dirs: Vec::new(),
            },
            None,
            String::new(),
        );
        let mut outcome = UndoOutcome {
            change,
            not_refreshed: None,
            snapshot,
            changed: Vec::new(),
            confirmed_after_lost_reply: false,
            field_labels: BTreeMap::new(),
        };
        assert_eq!(
            undone_message(&outcome),
            "Took back “update T-1”. T-1 “task 1” is removed again."
        );
        outcome.confirmed_after_lost_reply = true;
        assert_eq!(
            undone_message(&outcome),
            "Took back “update T-1” (confirmed after lost reply). T-1 “task 1” is removed again."
        );
    }

    #[test]
    fn title_change_omits_repeated_restored_title_while_removal_and_other_edits_keep_it() {
        let title_only = UndoneTask {
            key: cadet_core::TaskKey::new("WRK".to_string(), 1),
            title: "Previous".into(),
            effect: UndoEffect::Changed {
                values: vec![("title".into(), "Previous".into())],
                body: false,
            },
        };
        assert_eq!(
            effect_on(&title_only, &BTreeMap::new()),
            "WRK-1 has title “Previous” again"
        );

        let title_and_state = UndoneTask {
            key: cadet_core::TaskKey::new("WRK".to_string(), 1),
            title: "Previous".into(),
            effect: UndoEffect::Changed {
                values: vec![
                    ("state".into(), "todo".into()),
                    ("title".into(), "Previous".into()),
                ],
                body: false,
            },
        };
        assert_eq!(
            effect_on(&title_and_state, &BTreeMap::new()),
            "WRK-1 has state “todo” and title “Previous” again"
        );

        let long_title = "x".repeat(60);
        let long_title_change = UndoneTask {
            key: cadet_core::TaskKey::new("WRK".to_string(), 1),
            title: long_title.clone(),
            effect: UndoEffect::Changed {
                values: vec![("title".into(), long_title)],
                body: false,
            },
        };
        assert_eq!(
            effect_on(&long_title_change, &BTreeMap::new()),
            "WRK-1 has its earlier title again"
        );

        let state_only = UndoneTask {
            key: cadet_core::TaskKey::new("WRK".to_string(), 1),
            title: "Previous".into(),
            effect: UndoEffect::Changed {
                values: vec![("state".into(), "todo".into())],
                body: false,
            },
        };
        assert_eq!(
            effect_on(&state_only, &BTreeMap::new()),
            "WRK-1 “Previous” has state “todo” again"
        );

        let removed = UndoneTask {
            key: cadet_core::TaskKey::new("WRK".to_string(), 1),
            title: "Previous".into(),
            effect: UndoEffect::Removed,
        };
        assert_eq!(
            effect_on(&removed, &BTreeMap::new()),
            "WRK-1 “Previous” is removed again"
        );
    }
}
