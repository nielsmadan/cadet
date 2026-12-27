use crate::service::ProjectSnapshot;
use crate::state::AppModel;
use crate::task_changes::task_number_label;
use crate::theme::CadetPalette;
use crate::views::glyphs::svg_icon;
use crate::window::CadetWindow;
use cadet_app::outbox::{
    OutboxProblem, OutboxProject, ProblemResolution, TaskChange, WaitingChange,
};
use cadet_core::{Task, TaskKey, merge::TaskField};
use cadet_sources::outbox::client_project_id;
use gpui::{
    AnyElement, AnyView, App, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, WeakEntity,
    Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{h_flex, tooltip::Tooltip, v_flex};
use std::collections::BTreeSet;

pub(crate) fn task_number(
    key: &TaskKey,
    id: impl FnOnce() -> String,
    palette: &CadetPalette,
) -> AnyElement {
    let label = div()
        .font_family(palette.mono_font)
        .child(task_number_label(key));
    if key.number == 0 {
        label
            .id(id())
            .tooltip(temporary_number_tooltip)
            .into_any_element()
    } else {
        label.into_any_element()
    }
}

pub(super) fn temporary_number_tooltip(window: &mut Window, cx: &mut App) -> AnyView {
    Tooltip::new("Waiting for a task number").build(window, cx)
}

pub(crate) fn task_waiting(
    model: &AppModel,
    project: &str,
    uid: &str,
    snapshot: Option<&ProjectSnapshot>,
    id: impl FnOnce() -> String,
    palette: &CadetPalette,
) -> Option<AnyElement> {
    let is_saving = model.pending_changes.contains(project, uid);
    let is_waiting = snapshot
        .and_then(|p| p.remote.as_ref())
        .is_some_and(|remote| remote.queue.waiting(uid));
    let label = if is_saving {
        "Saving on this Mac"
    } else if is_waiting {
        "Waiting to be sent"
    } else {
        return None;
    };
    Some(
        div()
            .id(id())
            .flex_shrink_0()
            .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
            .text_size(px(13.))
            .text_color(palette.text_muted)
            .child("◷")
            .into_any_element(),
    )
}

pub(crate) fn project_waiting(
    model: &AppModel,
    project: &ProjectSnapshot,
    palette: &CadetPalette,
) -> Option<AnyElement> {
    let target = cadet_sources::outbox::target(&project.project).ok()?;
    let count = model
        .sync_status
        .waiting
        .iter()
        .filter(|row| row.project == target)
        .count();
    if count == 0 {
        return None;
    }
    let reason = blocked_reason(model, &target);
    let caption = waiting_label(count);
    let tooltip: SharedString = reason
        .as_ref()
        .map_or_else(|| caption.clone(), |reason| format!("{caption}. {reason}"))
        .into();
    let color = if reason.is_some() {
        palette.warning
    } else {
        palette.text_muted
    };
    Some(
        h_flex()
            .id(format!("project-waiting-{}", project.project.id))
            .gap(px(3.))
            .items_center()
            .text_size(px(11.))
            .text_color(color)
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .child(svg_icon("icons/clock.svg", 12., color))
            .child(count.to_string())
            .into_any_element(),
    )
}

pub(crate) fn status_button(
    model: &AppModel,
    opened: bool,
    palette: &CadetPalette,
    weak: WeakEntity<CadetWindow>,
) -> Option<AnyElement> {
    let status = &model.sync_status;
    let problems = status.problems.len()
        + status
            .waiting
            .iter()
            .map(|row| &row.project)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|project| blocked_reason(model, project).is_some())
            .count()
        + usize::from(status.error.is_some());
    let count = if problems == 0 {
        status.waiting.len()
    } else {
        problems
    };
    if count == 0 && !opened {
        return None;
    }
    let icon = if problems == 0 {
        "icons/clock.svg"
    } else {
        "icons/triangle-alert.svg"
    };
    let color = if problems == 0 {
        palette.text_muted
    } else {
        palette.warning
    };
    let tooltip = if problems == 0 {
        "Waiting changes"
    } else {
        "Sync problems"
    };
    Some(
        h_flex()
            .id("titlebar-sync-status")
            .debug_selector(|| "titlebar-sync-status".into())
            .h(px(24.))
            .px(px(6.))
            .gap(px(4.))
            .items_center()
            .rounded(px(5.))
            .cursor_pointer()
            .text_size(px(11.))
            .text_color(color)
            .hover(|style| style.bg(palette.surface_hover))
            .tooltip(move |window, cx| Tooltip::new(tooltip).build(window, cx))
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(move |_, window, cx| {
                let _ = weak.update(cx, |view, cx| view.set_sync_page(!opened, window, cx));
            })
            .child(svg_icon(icon, 14., color))
            .when(count > 0, |item| item.child(count.to_string()))
            .into_any_element(),
    )
}

pub(crate) fn page(
    model: &AppModel,
    palette: &CadetPalette,
    weak: WeakEntity<CadetWindow>,
) -> AnyElement {
    let status = &model.sync_status;
    let back = weak.clone();
    let projects: BTreeSet<_> = status
        .waiting
        .iter()
        .map(|row| &row.project)
        .chain(status.problems.iter().map(|row| &row.project))
        .collect();
    v_flex()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .bg(palette.canvas)
        .child(
            h_flex()
                .h(px(44.))
                .flex_shrink_0()
                .px(px(16.))
                .gap(px(10.))
                .items_center()
                .border_b_1()
                .border_color(palette.border_subtle)
                .child(action("sync-back", "Back", palette, move |window, cx| {
                    let _ = back.update(cx, |view, cx| view.set_sync_page(false, window, cx));
                }))
                .child(
                    div()
                        .text_size(px(15.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Task sync"),
                ),
        )
        .child(
            v_flex()
                .id("sync-page")
                .debug_selector(|| "sync-page".into())
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(22.))
                .py(px(16.))
                .gap(px(16.))
                .when_some(status.error.clone(), |area, error| {
                    area.child(div().text_color(palette.danger).child(error))
                })
                .when(projects.is_empty() && status.error.is_none(), |area| {
                    area.child(
                        div()
                            .text_color(palette.text_muted)
                            .text_size(px(13.))
                            .child("All changes are up to date."),
                    )
                })
                .children(projects.into_iter().map(|target| {
                    let waiting = status.waiting.iter().filter(|row| &row.project == target);
                    let count = waiting.clone().count();
                    let problems = status.problems.iter().filter(|row| &row.project == target);
                    let name = target_project(model, target)
                        .map(ProjectSnapshot::display_name)
                        .unwrap_or_else(|| client_project_id(target));
                    let reason = blocked_reason(model, target);
                    let retry = weak.clone();
                    let retry_target = target.clone();
                    v_flex()
                        .gap(px(8.))
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .flex_1()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_size(px(13.))
                                        .child(name),
                                )
                                .when(count > 0, |row| {
                                    row.child(
                                        div()
                                            .text_color(palette.text_muted)
                                            .text_size(px(12.))
                                            .child(waiting_label(count)),
                                    )
                                    .child(action(
                                        format!("sync-try-{}", client_project_id(target)),
                                        "Try now",
                                        palette,
                                        move |_, cx| {
                                            let _ = retry.update(cx, |view, cx| {
                                                view.try_sync_project(retry_target.clone(), cx)
                                            });
                                        },
                                    ))
                                }),
                        )
                        .when_some(reason, |section, reason| {
                            section.child(
                                div()
                                    .text_color(palette.warning)
                                    .text_size(px(12.))
                                    .child(reason),
                            )
                        })
                        .children(
                            problems.map(|problem| problem_card(model, problem, palette, &weak)),
                        )
                        .children(waiting.map(|change| waiting_card(model, change, palette, &weak)))
                })),
        )
        .into_any_element()
}

fn target_project<'a>(model: &'a AppModel, project: &OutboxProject) -> Option<&'a ProjectSnapshot> {
    model
        .project_snapshot(&client_project_id(project))
        .filter(|snapshot| {
            cadet_sources::outbox::target(&snapshot.project).is_ok_and(|bound| &bound == project)
        })
}

fn blocked_reason(model: &AppModel, project: &OutboxProject) -> Option<String> {
    model
        .sync_status
        .blocked
        .get(project)
        .cloned()
        .or_else(|| target_project(model, project).and_then(|p| model.remote_advice(&p.project.id)))
}

fn waiting_label(count: usize) -> String {
    if count == 1 {
        "1 change waiting".into()
    } else {
        format!("{count} changes waiting")
    }
}

fn change_label(change: &TaskChange) -> String {
    match (change.before(), change.after()) {
        (None, _) => "Create task".into(),
        (_, None) => "Delete task".into(),
        _ => format!(
            "Change {}",
            change
                .fields()
                .iter()
                .map(|field| match field {
                    TaskField::Due => "due date",
                    TaskField::Prerequisites => "prerequisites",
                    _ => field.name(),
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn task_label(model: &AppModel, project: &OutboxProject, change: &TaskChange) -> String {
    let task = change.task();
    let key = target_project(model, project)
        .and_then(|p| p.remote.as_ref())
        .map_or_else(
            || task.key.clone(),
            |remote| remote.names.client_key(&task.key).into_owned(),
        );
    format!("{} · {}", task_number_label(&key), task.title)
}

fn card(palette: &CadetPalette, title: String, operation: String) -> gpui::Div {
    v_flex()
        .gap(px(6.))
        .p(px(12.))
        .rounded(px(7.))
        .border_1()
        .border_color(palette.border_subtle)
        .bg(palette.surface)
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(13.))
                .child(title),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(palette.text_secondary)
                .child(operation),
        )
}

fn waiting_card(
    model: &AppModel,
    change: &WaitingChange,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let change = change.clone();
    let weak = weak.clone();
    card(
        palette,
        task_label(model, &change.project, &change.change),
        change_label(&change.change),
    )
    .child(if change.can_take_back {
        h_flex()
            .child(action(
                format!("take-back-{}", change.id.as_str()),
                "Take back",
                palette,
                move |_, cx| {
                    let _ = weak.update(cx, |view, cx| {
                        view.take_back_sync_change(change.project.clone(), change.id.clone(), cx)
                    });
                },
            ))
            .into_any_element()
    } else {
        div()
            .text_size(px(12.))
            .text_color(palette.text_muted)
            .child("This change may already have reached the server.")
            .into_any_element()
    })
    .into_any_element()
}

fn problem_card(
    model: &AppModel,
    problem: &OutboxProblem,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let discard = problem.clone();
    let retry = problem.clone();
    let weak_discard = weak.clone();
    let weak_retry = weak.clone();
    let use_mine = problem.retry_action == Some(ProblemResolution::UseMine);
    let comparison_value = model.sync_status.server_values.get(&problem.id);
    let server = comparison_value.and_then(|value| value.as_ref().ok()?.as_ref());
    let error = comparison_value.and_then(|value| value.as_ref().err());
    let saved_text = problem.change.after().and_then(|task| {
        if problem.change.before().is_none() {
            return Some(("Copy saved draft", draft_text(task)));
        }
        (!task.body.is_empty() && problem.change.fields().contains(&TaskField::Description))
            .then(|| ("Copy description", task.body.clone()))
    });
    let resolution = problem
        .retry_action
        .filter(|action| *action != ProblemResolution::UseMine || server.is_some());
    let shown = server.cloned().map(Box::new);
    let reason = problem
        .reason
        .split_once(" — run `cadet ")
        .map_or(problem.reason.as_str(), |(reason, _)| reason);
    let reason = target_project(model, &problem.project)
        .and_then(|project| project.remote.as_ref())
        .filter(|_| {
            reason.starts_with("cannot delete ")
                || reason.starts_with("cannot close ")
                || reason.contains("sub-task")
        })
        .map_or_else(
            || reason.to_owned(),
            |remote| remote.names.display_hierarchy_refusal(reason),
        );
    card(
        palette,
        task_label(model, &problem.project, &problem.change),
        change_label(&problem.change),
    )
    .child(
        div()
            .text_size(px(12.))
            .text_color(palette.warning)
            .child("Could not be saved on the server"),
    )
    .child(
        div()
            .debug_selector(|| format!("sync-reason-{reason}"))
            .text_size(px(12.))
            .text_color(palette.text_secondary)
            .child(reason.clone()),
    )
    .when(use_mine || problem.change.after().is_some(), |item| {
        item.child(comparison(problem, server, palette))
    })
    .when_some(error, |item, error| {
        item.child(
            div()
                .text_size(px(12.))
                .text_color(palette.warning)
                .child(format!("Could not read the server value. {error}")),
        )
    })
    .child(
        h_flex()
            .gap(px(6.))
            .when_some(resolution, |row, resolution| {
                let label = match resolution {
                    ProblemResolution::UseMine if retry.change.after().is_none() => "Delete anyway",
                    ProblemResolution::UseMine => "Use mine",
                    ProblemResolution::CloseAnyway => "Close anyway",
                    _ => "Retry",
                };
                row.child(action(
                    format!("sync-retry-{}", retry.id.as_str()),
                    label,
                    palette,
                    move |_, cx| {
                        let _ = weak_retry.update(cx, |view, cx| {
                            view.resolve_sync_problem(
                                retry.project.clone(),
                                retry.id.clone(),
                                resolution,
                                shown.clone(),
                                cx,
                            )
                        });
                    },
                ))
            })
            .when_some(saved_text, |row, (label, text)| {
                row.child(action(
                    format!("sync-copy-{}", problem.id.as_str()),
                    label,
                    palette,
                    move |_, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()))
                    },
                ))
            })
            .child(action(
                format!("sync-drop-{}", discard.id.as_str()),
                if use_mine {
                    "Keep the server’s"
                } else {
                    "Drop"
                },
                palette,
                move |window, cx| {
                    let _ = weak_discard.update(cx, |view, cx| {
                        view.confirm_sync_drop(
                            discard.project.clone(),
                            discard.id.clone(),
                            window,
                            cx,
                        );
                    });
                },
            )),
    )
    .into_any_element()
}

fn draft_text(task: &Task) -> String {
    [task.title.clone(), task.body.clone()]
        .into_iter()
        .filter(|text| !text.is_empty())
        .chain(
            task.fields
                .iter()
                .map(|(name, value)| format!("{name} · {}", cadet_app::render_field_value(value))),
        )
        .collect::<Vec<_>>()
        .join("\n")
}

fn comparison(issue: &OutboxProblem, server: Option<&Task>, palette: &CadetPalette) -> AnyElement {
    let mine = issue.change.after();
    let fields = match (issue.change.before(), mine, server) {
        (Some(base), None, Some(current)) => {
            cadet_core::merge::merge_task(base, current, base).changed
        }
        _ => issue.change.fields(),
    };
    let value = |task: Option<&Task>| {
        task.map_or_else(
            || "Delete task".into(),
            |task| {
                if fields.is_empty() {
                    return draft_text(task);
                }
                fields
                    .iter()
                    .map(|field| match field {
                        TaskField::Title => task.title.clone(),
                        TaskField::State => task.state.clone(),
                        TaskField::Due => task.due.clone().unwrap_or_else(|| "No due date".into()),
                        TaskField::Priority => task.priority.to_string(),
                        TaskField::Tags => task.tags.join(", "),
                        TaskField::Prerequisites => task.depends_on.join(", "),
                        TaskField::Parent => task
                            .parent
                            .as_ref()
                            .map_or_else(|| "No parent".into(), |uid| uid.as_str().to_owned()),
                        TaskField::Description => task.body.clone(),
                        TaskField::Custom(name) => task
                            .fields
                            .get(name)
                            .map_or_else(|| "Empty".into(), cadet_app::render_field_value),
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            },
        )
    };
    let column = |label: &str, value: String| {
        v_flex()
            .min_w_0()
            .flex_1()
            .gap(px(3.))
            .p(px(8.))
            .rounded(px(5.))
            .bg(palette.surface_elevated)
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(palette.text_muted)
                    .child(label.to_owned()),
            )
            .child(div().text_size(px(12.)).whitespace_normal().child(value))
    };
    let compare = issue.retry_action == Some(ProblemResolution::UseMine);
    h_flex()
        .items_start()
        .gap(px(7.))
        .when(compare, |row| {
            row.child(column(
                "Server",
                server.map_or_else(
                    || "Waiting for the server’s value".into(),
                    |task| value(Some(task)),
                ),
            ))
        })
        .child(column("Yours", value(mine)))
        .into_any_element()
}

pub(crate) fn action(
    id: impl Into<String>,
    label: &'static str,
    palette: &CadetPalette,
    click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let id = id.into();
    let accent = palette.accent;
    div()
        .id(id.clone())
        .debug_selector(move || id)
        .role(gpui::Role::Button)
        .aria_label(label)
        .focusable()
        .tab_stop(true)
        .focus_visible(move |style| style.border_color(accent))
        .px(px(8.))
        .py(px(4.))
        .rounded(px(5.))
        .border_1()
        .border_color(palette.border)
        .bg(palette.surface_elevated)
        .text_size(px(12.))
        .cursor_pointer()
        .hover(|item| item.bg(palette.surface_hover))
        .on_click(move |_, window, cx| click(window, cx))
        .child(label)
        .into_any_element()
}
