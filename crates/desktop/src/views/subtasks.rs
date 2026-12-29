use std::cell::RefCell;
use std::rc::Rc;

use cadet_core::{SubTaskItem, TaskKey, TaskUid};
use gpui::{
    AnyElement, App, InteractiveElement as _, IntoElement, ParentElement as _, Role,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::{h_flex, tooltip::Tooltip, v_flex};

use super::detail::section_label;
use super::triage::{CloseSlot, OwnedDialogSpec, TriageContext, open_owned_dialog};
use crate::service::{CloseQuestion, Progress, TaskDetailData, TaskRef};
use crate::state::AppModel;
use crate::theme::CadetPalette;
use crate::window::CadetWindow;

pub(super) fn button(
    id: &'static str,
    label: impl Into<String>,
    enabled: bool,
    palette: &CadetPalette,
    action: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let label = label.into();
    let accent = palette.accent;
    let hover = palette.surface_hover;
    h_flex()
        .id(id)
        .debug_selector(move || id.into())
        .role(Role::Button)
        .aria_label(label.clone())
        .rounded(px(4.))
        .border_1()
        .border_color(palette.border)
        .bg(palette.surface_elevated)
        .px(px(6.))
        .h(px(23.))
        .items_center()
        .text_size(px(11.))
        .text_color(palette.text_secondary)
        .child(label)
        .when(enabled, |el| {
            el.focusable()
                .tab_stop(true)
                .focus_visible(move |s| s.border_color(accent))
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .on_click(move |_, window, cx| action(window, cx))
        })
        .when(!enabled, |el| el.opacity(0.45))
        .into_any_element()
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

pub(super) fn section(
    detail: &TaskDetailData,
    model: &AppModel,
    show_finished: bool,
    blocked: bool,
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
            .text_size(px(11.))
            .text_color(palette.text_muted)
            .child(message)
            .into_any_element();
    }
    let task = TaskRef {
        project_id: detail.project.id.clone(),
        key: detail.task.key.clone(),
        uid: detail.task.uid.as_str().to_string(),
    };
    let weak_picker = weak.clone();
    let picker = button(
        "detail-set-parent",
        if hierarchy.parent.is_some() {
            "Change"
        } else {
            "Set parent"
        },
        !blocked,
        palette,
        move |window, cx| {
            let _ = weak_picker.update(cx, |w, cx| w.open_parent_picker(window, cx));
        },
    );
    let weak_add = weak.clone();
    let add = button(
        "detail-add-sub-task",
        "Add sub-task",
        !blocked,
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
            blocked,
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
                div()
                    .debug_selector(move || message.to_string())
                    .flex_1()
                    .text_size(px(11.))
                    .text_color(palette.text_muted)
                    .child(message)
                    .into_any_element()
            }
        };
        area = area
            .child(
                h_flex()
                    .items_center()
                    .gap(px(5.))
                    .justify_between()
                    .child(section_label("Parent", palette))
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
            .child(section_label("Sub-tasks", palette))
            .when_some(progress.as_ref(), |el, progress| {
                el.child(count(progress, palette, &task.uid))
            })
            .child(add),
    );
    for warning in &hierarchy.warnings {
        area = area.child(
            div()
                .text_size(px(11.))
                .text_color(palette.warning)
                .child(warning.clone()),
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
    let render = |item: &SubTaskItem| {
        let project_id = item.project.as_deref().unwrap_or(&task.project_id);
        let row = rows.get(&(project_id, item.uid.as_str())).copied();
        let Some(key) = row
            .map(|row| row.summary.key.clone())
            .or_else(|| TaskKey::parse(&item.key))
        else {
            return div().child(item.key.clone()).into_any_element();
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
                palette,
                weak,
            ))
            .child(remove_link(
                &target,
                detail.task.uid.clone().into(),
                false,
                blocked,
                palette,
                weak,
            ))
            .into_any_element()
    };
    area = area.children(
        hierarchy
            .sub_tasks
            .iter()
            .filter(|item| !item.is_terminal)
            .map(render),
    );
    if finished >= 10 {
        let weak = weak.clone();
        let label = if show_finished {
            "Hide finished".into()
        } else {
            format!("{finished} finished")
        };
        area = area.child(button(
            "detail-show-finished",
            label,
            true,
            palette,
            move |_, cx| {
                let _ = weak.update(cx, |w, cx| {
                    if let Some(editor) = w.detail_editor_mut() {
                        editor.show_finished = !editor.show_finished;
                        cx.notify();
                    }
                });
            },
        ));
    }
    if finished < 10 || show_finished {
        area = area.children(
            hierarchy
                .sub_tasks
                .iter()
                .filter(|item| item.is_terminal)
                .map(render),
        );
    }
    area.into_any_element()
}

fn remove_link(
    target: &TaskRef,
    expected: Option<TaskUid>,
    parent: bool,
    blocked: bool,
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
    let weak = weak.clone();
    let hover = palette.danger.alpha(0.16);
    let focus = palette.accent;
    div()
        .id(id.clone())
        .debug_selector(move || id)
        .role(Role::Button)
        .aria_label(label.clone())
        .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
        .size(px(21.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .text_color(palette.text_muted)
        .when(!blocked, |el| {
            el.focusable()
                .tab_stop(true)
                .focus_visible(move |s| s.bg(focus.alpha(0.2)))
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |w, cx| {
                        w.request_parent_change(task.clone(), expected.clone(), None, cx)
                    });
                })
        })
        .when(blocked, |el| el.opacity(0.45))
        .child(super::glyphs::svg_icon(
            "icons/x.svg",
            12.,
            palette.text_muted,
        ))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn link(
    row: Option<&crate::service::TaskRow>,
    from: &TaskRef,
    target: &TaskRef,
    title: &str,
    state: Option<&str>,
    finished: bool,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let number = crate::task_changes::task_number_label(&target.key);
    let key = if target.project_id == from.project_id {
        number
    } else {
        format!("{}/{}", target.project_id, number)
    };
    let available = row.is_some();
    let id = format!("detail-link-{}", target.uid);
    let label = format!("Open {key} {title} {}", state.unwrap_or(""));
    let target = target.clone();
    let uid = target.uid.clone();
    let weak = weak.clone();
    let hover = palette.surface_hover;
    let focus = palette.accent;
    v_flex()
        .id(id.clone())
        .debug_selector(move || id)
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
        .when(available, |el| {
            el.role(Role::Button)
                .aria_label(label)
                .focusable()
                .tab_stop(true)
                .focus_visible(move |s| s.border_color(focus))
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .on_click(move |_, window, cx| {
                    let _ = weak.update(cx, |w, cx| {
                        w.navigate_to_prerequisite(target.clone(), window, cx)
                    });
                })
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
                .when_some(state, |el, state| el.child(state.to_string()))
                .when_some(row.and_then(|r| r.progress.as_ref()), |el, progress| {
                    el.child(count_badge(progress, palette, &uid))
                }),
        )
        .child(div().truncate().child(if available {
            title.to_string()
        } else {
            "Task cannot be read.".into()
        }))
        .into_any_element()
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
    let title = format!(
        "Close {}?",
        crate::task_changes::task_number_label(&question.task.key)
    );
    let (_, dismiss) = open_owned_dialog(
        ctx.registry,
        OwnedDialogSpec {
            title,
            width: 430.,
            initial_focus: Rc::new(|_, _| {}),
            body: Rc::new(move |_, _| {
                let cancel = close.clone();
                let proceed = close.clone();
                let question = question.clone();
                let weak = weak.clone();
                v_flex()
                    .w_full()
                    .p(px(12.))
                    .gap(px(14.))
                    .text_size(px(13.))
                    .child(
                        div()
                            .debug_selector({
                                let reason = question.reason.clone();
                                move || format!("close-question-{reason}")
                            })
                            .child(question.reason.clone()),
                    )
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .justify_end()
                            .child(button(
                                "close-cancel",
                                "Cancel",
                                true,
                                &palette,
                                move |window, cx| {
                                    if let Some(dismiss) = cancel.borrow().clone() {
                                        dismiss(window, cx);
                                    }
                                },
                            ))
                            .child(button(
                                "close-anyway",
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
                            )),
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
