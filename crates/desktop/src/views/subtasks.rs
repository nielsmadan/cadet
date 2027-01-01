use std::cell::RefCell;
use std::rc::Rc;

use cadet_core::{SubTaskItem, TaskKey, TaskUid};
use gpui::{
    AnyElement, App, InteractiveElement as _, IntoElement, ParentElement as _, Role,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::{h_flex, tooltip::Tooltip, v_flex};

use super::a11y::{
    FocusRevealCtx, accessible_button, accessible_button_with_focus,
    accessible_disclosure_with_focus, accessible_label_node, accessible_primary_button,
};
use super::detail::section_label;
use super::triage::{CloseSlot, OwnedDialogSpec, TriageContext, open_owned_dialog};
use crate::service::{CloseQuestion, Progress, TaskDetailData, TaskRef};
use crate::state::{AppModel, DetailRights};
use crate::theme::CadetPalette;
use crate::window::CadetWindow;

#[allow(clippy::too_many_arguments)]
pub(super) fn button_with_aria(
    id: &'static str,
    label: impl Into<String>,
    aria_label: impl Into<String>,
    enabled: bool,
    reveal: Option<&FocusRevealCtx>,
    palette: &CadetPalette,
    action: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let label = label.into();
    let aria_label = aria_label.into();
    let palette = *palette;
    let build = move |focus: Option<&gpui::FocusHandle>| {
        let hover = palette.surface_hover;
        let base = h_flex().id(id).debug_selector(move || id.into());
        let btn = if let Some(focus) = focus {
            accessible_button_with_focus(base, focus, aria_label, enabled, &palette, action)
        } else {
            accessible_button(base, aria_label, enabled, &palette, action)
        };
        btn.rounded(px(4.))
            .border_1()
            .border_color(palette.border)
            .bg(palette.surface_elevated)
            .px(px(6.))
            .h(px(23.))
            .items_center()
            .text_size(px(11.))
            .text_color(palette.text_secondary)
            .when(enabled, |el| el.hover(move |s| s.bg(hover)))
            .when(!enabled, |el| el.opacity(0.45))
            .child(label)
            .into_any_element()
    };
    if let Some(reveal) = reveal {
        reveal.control(id, move |focus| build(Some(focus)))
    } else {
        build(None)
    }
}

pub(super) fn count(progress: &Progress, palette: &CadetPalette, uid: &str) -> AnyElement {
    let label = progress.label();
    count_inner(progress, palette, uid)
        .role(Role::Label)
        .aria_value(format!("{label} sub-tasks done"))
        .into_any_element()
}

pub(super) fn count_badge(progress: &Progress, palette: &CadetPalette, uid: &str) -> AnyElement {
    count_inner(progress, palette, uid).into_any_element()
}

fn count_inner(
    progress: &Progress,
    palette: &CadetPalette,
    uid: &str,
) -> gpui::Stateful<gpui::Div> {
    let label = progress.label();
    let explanation = progress.explanation.clone();
    let id = format!("sub-task-count-{uid}");
    div()
        .id(id.clone())
        .debug_selector(move || id)
        .flex_shrink_0()
        .text_size(px(11.))
        .text_color(if progress.counts.incomplete {
            palette.warning
        } else {
            palette.text_muted
        })
        .when(progress.counts.incomplete, |el| {
            el.aria_description(explanation.clone())
                .tooltip(move |window, cx| Tooltip::new(explanation.clone()).build(window, cx))
        })
        .child(label)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn section(
    detail: &TaskDetailData,
    model: &AppModel,
    show_finished: bool,
    rights: DetailRights,
    reveal: &FocusRevealCtx,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let hierarchy = &detail.hierarchy;
    let area = v_flex()
        .w_full()
        .px(px(16.))
        .py(px(14.))
        .gap(px(7.))
        .border_b_1()
        .border_color(palette.border_subtle);
    if detail.parent_support != Some(true) {
        let message = if detail.parent_support == Some(false) {
            cadet_core::UNSUPPORTED_PARENT_MESSAGE.to_string()
        } else if let Some(warning) = hierarchy.warnings.first() {
            warning.clone()
        } else {
            "Refresh this project to check whether the server supports sub-tasks.".into()
        };
        return area
            .child(
                accessible_label_node("detail-subtasks-unsupported", message)
                    .text_size(px(11.))
                    .text_color(palette.text_muted),
            )
            .into_any_element();
    }
    let task = TaskRef {
        project_id: detail.project.id.clone(),
        key: detail.task.key.clone(),
        uid: detail.task.uid.as_str().to_string(),
    };
    let weak_picker = weak.clone();
    let (picker_label, picker_aria) = if hierarchy.parent.is_some() {
        ("Change", "Change parent")
    } else {
        ("Set parent", "Set parent")
    };
    let picker = button_with_aria(
        "detail-set-parent",
        picker_label,
        picker_aria,
        rights.parent,
        Some(reveal),
        palette,
        move |window, cx| {
            let _ = weak_picker.update(cx, |w, cx| w.open_parent_picker(window, cx));
        },
    );
    let weak_add = weak.clone();
    let add = button_with_aria(
        "detail-add-sub-task",
        "Add sub-task",
        "Add sub-task",
        rights.create && rights.parent,
        Some(reveal),
        palette,
        move |window, cx| {
            let _ = weak_add.update(cx, |w, cx| w.open_sub_task(window, cx));
        },
    );
    if hierarchy.parent.is_none() && hierarchy.sub_tasks.is_empty() && hierarchy.warnings.is_empty()
    {
        return area
            .child(h_flex().gap(px(7.)).child(picker).child(add))
            .into_any_element();
    }
    let mut area = area;
    if let Some(parent) = &hierarchy.parent {
        let target = parent
            .key
            .as_deref()
            .and_then(TaskKey::parse)
            .map(|key| TaskRef {
                project_id: parent
                    .project
                    .clone()
                    .unwrap_or_else(|| task.project_id.clone()),
                uid: parent.uid.clone(),
                key,
            });
        let remove = remove_link(
            &task,
            detail.task.parent.clone(),
            true,
            rights.parent,
            reveal,
            palette,
            weak,
        );
        let label = match target {
            Some(target) => link(
                model
                    .project_snapshot(&target.project_id)
                    .filter(|p| p.error.is_none())
                    .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == target.uid)),
                &task,
                &target,
                parent.title.as_deref().unwrap_or(""),
                None,
                false,
                reveal,
                palette,
                weak,
            ),
            None => {
                let message = match parent.reason {
                    Some("ambiguous_uid") => "More than one task matches this parent.",
                    Some("unshared_project") => {
                        "Parent is in a project this server does not share."
                    }
                    _ => "Parent cannot be read.",
                };
                accessible_label_node("detail-parent-unreadable", message)
                    .debug_selector(move || message.to_string())
                    .flex_1()
                    .text_size(px(11.))
                    .text_color(palette.text_muted)
                    .into_any_element()
            }
        };
        area = area
            .child(
                h_flex()
                    .items_center()
                    .gap(px(5.))
                    .justify_between()
                    .child(section_label("detail-section-parent", "Parent", palette))
                    .child(picker),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(5.))
                    .mb(px(8.))
                    .child(label)
                    .child(remove),
            );
    } else {
        area = area.child(picker);
    }
    let progress = hierarchy
        .counts
        .map(|counts| Progress {
            counts,
            explanation: hierarchy.warnings.join("\n"),
        })
        .or_else(|| model.detail_row(&task).and_then(|row| row.progress));
    area = area.child(
        h_flex()
            .gap(px(5.))
            .items_center()
            .justify_between()
            .child(section_label(
                "detail-section-subtasks",
                "Sub-tasks",
                palette,
            ))
            .when_some(progress.as_ref(), |el, progress| {
                el.child(count(progress, palette, &task.uid))
            })
            .child(add),
    );
    for (idx, warning) in hierarchy.warnings.iter().enumerate() {
        area = area.child(
            accessible_label_node(format!("detail-subtask-warning-{idx}"), warning.clone())
                .text_size(px(11.))
                .text_color(palette.warning),
        );
    }
    if hierarchy.sub_tasks.is_empty() {
        return area.into_any_element();
    }
    let projects: std::collections::HashSet<_> = hierarchy
        .sub_tasks
        .iter()
        .map(|child| child.project.as_deref().unwrap_or(&task.project_id))
        .collect();
    let finished = hierarchy
        .sub_tasks
        .iter()
        .filter(|item| item.is_terminal)
        .count();
    let rows: std::collections::HashMap<_, _> = model
        .projects()
        .filter(|p| p.error.is_none() && projects.contains(p.project.id.as_str()))
        .flat_map(|p| {
            p.tasks
                .iter()
                .map(|row| ((p.project.id.as_str(), row.summary.uid.as_str()), row))
        })
        .collect();
    let mut next_idx = 0usize;
    let mut render = |item: &SubTaskItem| {
        let idx = next_idx;
        next_idx += 1;
        let project_id = item.project.as_deref().unwrap_or(&task.project_id);
        let row = rows.get(&(project_id, item.uid.as_str())).copied();
        let Some(key) = row
            .map(|row| row.summary.key.clone())
            .or_else(|| TaskKey::parse(&item.key))
        else {
            return h_flex()
                .id(format!("detail-subtask-raw-item-{idx}-{}", item.uid))
                .role(Role::ListItem)
                .w_full()
                .child(accessible_label_node(
                    format!("detail-subtask-raw-{idx}-{}", item.uid),
                    item.key.clone(),
                ))
                .into_any_element();
        };
        let target = TaskRef {
            project_id: item
                .project
                .clone()
                .unwrap_or_else(|| task.project_id.clone()),
            uid: item.uid.clone(),
            key,
        };
        h_flex()
            .id(format!(
                "detail-subtask-item-{idx}-{}-{}",
                target.project_id, target.uid
            ))
            .role(Role::ListItem)
            .w_full()
            .items_center()
            .gap(px(5.))
            .child(link(
                row,
                &task,
                &target,
                &item.title,
                Some(&item.state),
                item.is_terminal,
                reveal,
                palette,
                weak,
            ))
            .child(remove_link(
                &target,
                detail.task.uid.clone().into(),
                false,
                model.detail_rights(&target.project_id).parent,
                reveal,
                palette,
                weak,
            ))
            .into_any_element()
    };
    let mut list_items: Vec<AnyElement> = hierarchy
        .sub_tasks
        .iter()
        .filter(|item| !item.is_terminal)
        .map(&mut render)
        .collect();
    if finished >= 10 {
        let weak = weak.clone();
        let hover = palette.surface_hover;
        let (label, aria_label) = if show_finished {
            (
                "Hide finished".to_string(),
                "Hide finished sub-tasks".to_string(),
            )
        } else {
            (
                format!("{finished} finished"),
                format!("Show {finished} finished sub-tasks"),
            )
        };
        let palette_copy = *palette;
        list_items.push(reveal.control("detail-show-finished", move |focus| {
            accessible_disclosure_with_focus(
                h_flex()
                    .id("detail-show-finished")
                    .debug_selector(|| "detail-show-finished".into()),
                focus,
                aria_label,
                show_finished,
                true,
                &palette_copy,
                move |_, cx| {
                    let _ = weak.update(cx, |w, cx| {
                        if let Some(editor) = w.detail_editor_mut() {
                            editor.show_finished = !editor.show_finished;
                            cx.notify();
                        }
                    });
                },
            )
            .rounded(px(4.))
            .border_1()
            .border_color(palette_copy.border)
            .bg(palette_copy.surface_elevated)
            .px(px(6.))
            .h(px(23.))
            .items_center()
            .text_size(px(11.))
            .text_color(palette_copy.text_secondary)
            .hover(move |s| s.bg(hover))
            .child(label)
            .into_any_element()
        }));
    }
    if finished < 10 || show_finished {
        list_items.extend(
            hierarchy
                .sub_tasks
                .iter()
                .filter(|item| item.is_terminal)
                .map(&mut render),
        );
    }
    area.child(
        v_flex()
            .id("detail-subtasks-list")
            .role(Role::List)
            .aria_label("Sub-tasks")
            .gap(px(5.))
            .children(list_items),
    )
    .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn remove_link(
    target: &TaskRef,
    expected: Option<TaskUid>,
    parent: bool,
    enabled: bool,
    reveal: &FocusRevealCtx,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let task = target.clone();
    let id = if parent {
        "detail-remove-parent".to_string()
    } else {
        format!("detail-remove-sub-task-{}", task.uid)
    };
    let label = if parent {
        "Remove parent".into()
    } else {
        format!(
            "Remove {} from sub-tasks",
            crate::task_changes::task_number_label(&task.key)
        )
    };
    let aria_label = if parent {
        "Remove parent".into()
    } else if task.key.number == 0 {
        "Remove sub-task waiting for a task number".into()
    } else {
        label.clone()
    };
    let weak = weak.clone();
    let hover = palette.danger.alpha(0.16);
    let tooltip_label = label;
    let palette = *palette;
    let key = id.clone();
    reveal.control(key, move |focus| {
        accessible_button_with_focus(
            div().id(id.clone()).debug_selector(move || id),
            focus,
            aria_label,
            enabled,
            &palette,
            move |_, cx| {
                let _ = weak.update(cx, |w, cx| {
                    w.request_parent_change(task.clone(), expected.clone(), None, cx)
                });
            },
        )
        .tooltip(move |window, cx| Tooltip::new(tooltip_label.clone()).build(window, cx))
        .size(px(21.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .text_color(palette.text_muted)
        .when(enabled, |el| el.hover(move |s| s.bg(hover)))
        .when(!enabled, |el| el.opacity(0.45))
        .child(super::glyphs::svg_icon(
            "icons/x.svg",
            12.,
            palette.text_muted,
        ))
        .into_any_element()
    })
}

#[allow(clippy::too_many_arguments)]
fn link(
    row: Option<&crate::service::TaskRow>,
    from: &TaskRef,
    target: &TaskRef,
    title: &str,
    state: Option<&str>,
    finished: bool,
    reveal: &FocusRevealCtx,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let number = crate::task_changes::task_number_label(&target.key);
    let key = if target.project_id == from.project_id {
        number
    } else {
        format!("{}/{}", target.project_id, number)
    };
    let aria_number = super::sync::task_key_accessible_name(&target.key);
    let aria_key = if target.project_id == from.project_id {
        aria_number
    } else {
        format!("{}/{}", target.project_id, aria_number)
    };
    let available = row.is_some();
    let id = format!("detail-link-{}", target.uid);
    let progress = row.and_then(|r| r.progress.as_ref());
    let mut label = match state {
        Some(st) => format!("Open {aria_key}, {title}, {st}"),
        None => format!("Open {aria_key}, {title}"),
    };
    if let Some(p) = progress {
        label.push_str(&format!(", {} sub-tasks done", p.label()));
    }
    let incomplete_desc = progress
        .filter(|p| p.counts.incomplete && !p.explanation.is_empty())
        .map(|p| p.explanation.clone());
    let target = target.clone();
    let uid = target.uid.clone();
    let weak = weak.clone();
    let hover = palette.surface_hover;
    let state_text = state.map(str::to_string);
    let title_text = title.to_string();
    let progress_copy = progress.cloned();
    let palette = *palette;
    let finish = move |container: gpui::Stateful<gpui::Div>| {
        container
            .flex_1()
            .min_w_0()
            .gap(px(2.))
            .px(px(7.))
            .py(px(5.))
            .rounded(px(5.))
            .border_1()
            .border_color(palette.border_subtle)
            .bg(palette.surface)
            .text_size(px(11.))
            .text_color(if finished || !available {
                palette.text_muted
            } else {
                palette.text_primary
            })
            .child(
                h_flex()
                    .gap(px(6.))
                    .items_center()
                    .text_color(palette.text_secondary)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(palette.mono_font)
                            .child(key),
                    )
                    .when_some(state_text, |el, state| el.child(state))
                    .when_some(progress_copy, |el, progress| {
                        el.child(count_badge(&progress, &palette, &uid))
                    }),
            )
            .child(div().truncate().child(if available {
                title_text
            } else {
                "Task cannot be read.".into()
            }))
            .into_any_element()
    };
    if available {
        let pool_key = id.clone();
        reveal.control(pool_key, move |focus| {
            let base = v_flex().id(id.clone()).debug_selector(move || id);
            let container = accessible_button_with_focus(
                base,
                focus,
                label,
                true,
                &palette,
                move |window, cx| {
                    let _ = weak.update(cx, |w, cx| {
                        w.navigate_to_prerequisite(target.clone(), window, cx)
                    });
                },
            )
            .when_some(incomplete_desc, |el, desc| el.aria_description(desc))
            .hover(move |s| s.bg(hover));
            finish(container)
        })
    } else {
        let base = v_flex().id(id.clone()).debug_selector(move || id);
        let container = base
            .role(Role::Label)
            .aria_value(format!("{aria_key}, Task cannot be read."));
        finish(container)
    }
}

pub(crate) fn confirm_close(
    ctx: TriageContext,
    question: CloseQuestion,
    weak: WeakEntity<CadetWindow>,
    window: &mut Window,
    cx: &mut App,
) {
    let slot: CloseSlot = Rc::new(RefCell::new(None));
    let close = slot.clone();
    let palette = ctx.palette;
    let title = if question.task.key.number == 0 {
        "Close task?".into()
    } else {
        format!("Close {}?", question.task.key)
    };
    let cancel_focus = cx.focus_handle();
    let initial_cancel = cancel_focus.clone();
    let (_, dismiss) = open_owned_dialog(
        ctx.registry,
        OwnedDialogSpec {
            title,
            width: 430.,
            initial_focus: Rc::new(move |window, cx| {
                initial_cancel.focus(window, cx);
            }),
            body: Rc::new(move |_, _| {
                let cancel = close.clone();
                let proceed = close.clone();
                let question = question.clone();
                let weak = weak.clone();
                let cancel_focus = cancel_focus.clone();
                let reason = question.reason.clone();
                let reason_aria = reason.replace('◇', "a queued task");
                let reason_selector = reason.clone();
                v_flex()
                    .w_full()
                    .p(px(12.))
                    .gap(px(14.))
                    .text_size(px(13.))
                    .child(
                        div()
                            .id("close-question-reason")
                            .role(Role::Label)
                            .aria_value(reason_aria)
                            .debug_selector(move || format!("close-question-{reason_selector}"))
                            .child(reason),
                    )
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .justify_end()
                            .child(
                                accessible_button_with_focus(
                                    h_flex()
                                        .id("close-cancel")
                                        .debug_selector(|| "close-cancel".into()),
                                    &cancel_focus,
                                    "Cancel",
                                    true,
                                    &palette,
                                    move |window, cx| {
                                        if let Some(dismiss) = cancel.borrow().clone() {
                                            dismiss(window, cx);
                                        }
                                    },
                                )
                                .rounded(px(4.))
                                .border_1()
                                .border_color(palette.border)
                                .bg(palette.surface_elevated)
                                .px(px(10.))
                                .h(px(26.))
                                .items_center()
                                .text_size(px(12.))
                                .text_color(palette.text_secondary)
                                .hover(move |s| s.bg(palette.surface_hover))
                                .child("Cancel"),
                            )
                            .child(
                                accessible_primary_button(
                                    h_flex()
                                        .id("close-anyway")
                                        .debug_selector(|| "close-anyway".into()),
                                    "Close anyway",
                                    true,
                                    &palette,
                                    move |window, cx| {
                                        if let Some(dismiss) = proceed.borrow().clone() {
                                            dismiss(window, cx);
                                            let _ = weak.update(cx, |w, cx| {
                                                w.move_to_state(
                                                    question.task.clone(),
                                                    question.state.clone(),
                                                    true,
                                                    question.require_terminal,
                                                    cx,
                                                )
                                            });
                                        }
                                    },
                                )
                                .rounded(px(4.))
                                .border_1()
                                .border_color(palette.accent)
                                .bg(palette.accent)
                                .px(px(10.))
                                .h(px(26.))
                                .items_center()
                                .text_size(px(12.))
                                .text_color(palette.accent_foreground)
                                .hover(move |s| s.bg(palette.accent_hover))
                                .child("Close anyway"),
                            ),
                    )
                    .into_any_element()
            }),
            on_dismiss: None,
        },
        window,
        cx,
    );
    *slot.borrow_mut() = Some(dismiss);
}
