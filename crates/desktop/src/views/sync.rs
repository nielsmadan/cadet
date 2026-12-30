use crate::service::ProjectSnapshot;
use crate::state::AppModel;
use crate::task_changes::task_number_label;
use crate::theme::CadetPalette;
use crate::views::a11y::{
    accessible_button, accessible_button_with_focus, accessible_heading, accessible_label_node,
    accessible_toggle, is_cadet_control_context, live_alert, live_status,
};
use crate::views::conflict::{
    ComparisonField, ConflictComparisonProps, FieldContent, OtherSource, OtherVersion,
    ordered_task_fields, render_comparison, task_field_content, task_field_label,
};
use crate::views::glyphs::svg_icon;
use crate::window::CadetWindow;
use cadet_app::outbox::{
    OutboxProblem, OutboxProject, ProblemResolution, TaskChange, WaitingChange,
};
use cadet_core::{Task, TaskKey, merge::TaskField};
use cadet_sources::outbox::client_project_id;
use gpui::{
    AnyElement, AnyView, App, FocusHandle, FontWeight, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, Role, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{h_flex, tooltip::Tooltip, v_flex};
use std::collections::BTreeSet;

pub(crate) fn task_key_accessible_name(key: &TaskKey) -> String {
    if key.number == 0 {
        "Waiting for a task number".into()
    } else {
        key.to_string()
    }
}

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

pub(crate) fn task_waiting_label(
    model: &AppModel,
    project: &str,
    uid: &str,
    snapshot: Option<&ProjectSnapshot>,
) -> Option<&'static str> {
    let is_saving = model.pending_changes.contains(project, uid);
    let is_waiting = snapshot
        .and_then(|p| p.remote.as_ref())
        .is_some_and(|remote| remote.queue.waiting(uid));
    if is_saving {
        Some("Saving on this Mac")
    } else if is_waiting {
        Some("Waiting to be sent")
    } else {
        None
    }
}

pub(crate) fn task_waiting(
    model: &AppModel,
    project: &str,
    uid: &str,
    snapshot: Option<&ProjectSnapshot>,
    id: impl FnOnce() -> String,
    palette: &CadetPalette,
) -> Option<AnyElement> {
    let label = task_waiting_label(model, project, uid, snapshot)?;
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

pub(crate) fn task_waiting_accessible(
    model: &AppModel,
    project: &str,
    uid: &str,
    snapshot: Option<&ProjectSnapshot>,
    id: impl FnOnce() -> String,
    palette: &CadetPalette,
) -> Option<AnyElement> {
    let label = task_waiting_label(model, project, uid, snapshot)?;
    Some(
        div()
            .id(id())
            .role(gpui::Role::Label)
            .aria_value(label)
            .flex_shrink_0()
            .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
            .text_size(px(13.))
            .text_color(palette.text_muted)
            .child("◷")
            .into_any_element(),
    )
}

pub(crate) fn project_waiting_summary(
    model: &AppModel,
    project: &ProjectSnapshot,
) -> Option<String> {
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
    let caption = waiting_label(count);
    Some(
        blocked_reason(model, &target)
            .map_or_else(|| caption.clone(), |reason| format!("{caption}. {reason}")),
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
    let a11y_label = if problems > 0 {
        format!("Task sync, {}", problem_label(problems))
    } else if count > 0 {
        format!("Task sync, {}", waiting_label(count))
    } else {
        "Task sync".into()
    };
    Some(
        accessible_toggle(
            h_flex().id("titlebar-sync-status"),
            a11y_label,
            opened,
            true,
            palette,
            move |window, cx| {
                let _ = weak.update(cx, |view, cx| view.set_sync_page(!opened, window, cx));
            },
        )
        .debug_selector(|| "titlebar-sync-status".into())
        .h(px(24.))
        .px(px(6.))
        .gap(px(4.))
        .items_center()
        .rounded(px(5.))
        .text_size(px(11.))
        .text_color(color)
        .hover(|style| style.bg(palette.surface_hover))
        .tooltip(move |window, cx| Tooltip::new(tooltip).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(svg_icon(icon, 14., color))
        .when(count > 0, |item| item.child(count.to_string()))
        .into_any_element(),
    )
}

fn problem_label(count: usize) -> String {
    if count == 1 {
        "1 sync problem".into()
    } else {
        format!("{count} sync problems")
    }
}

pub(crate) fn page(
    model: &AppModel,
    pane_size: gpui::Size<gpui::Pixels>,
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
        .id("sync-page-root")
        .flex_1()
        .min_h_0()
        .min_w_0()
        .bg(palette.canvas)
        .child(
            h_flex()
                .id("sync-page-header")
                .role(Role::Toolbar)
                .aria_label("Task sync actions")
                .h(px(44.))
                .flex_shrink_0()
                .px(px(16.))
                .gap(px(10.))
                .items_center()
                .border_b_1()
                .border_color(palette.border_subtle)
                .child(action_with_aria(
                    "sync-back",
                    "Back",
                    "Back from Task sync",
                    palette,
                    move |window, cx| {
                        let _ = back.update(cx, |view, cx| view.set_sync_page(false, window, cx));
                    },
                ))
                .child(
                    accessible_heading("sync-page-heading", 1, "Task sync")
                        .text_size(px(15.))
                        .font_weight(FontWeight::SEMIBOLD),
                ),
        )
        .child(
            v_flex()
                .id("sync-page")
                .debug_selector(|| "sync-page".into())
                .role(Role::Region)
                .aria_label("Task sync")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(22.))
                .py(px(16.))
                .gap(px(16.))
                .when_some(status.error.clone(), |area, error| {
                    area.child(live_alert("sync-page-error", error).text_color(palette.danger))
                })
                .when(projects.is_empty() && status.error.is_none(), |area| {
                    area.child(
                        live_status("sync-page-empty", "All changes are up to date.")
                            .text_color(palette.text_muted)
                            .text_size(px(13.)),
                    )
                })
                .children(projects.into_iter().enumerate().map(|(proj_idx, target)| {
                    let waiting = status.waiting.iter().filter(|row| &row.project == target);
                    let count = waiting.clone().count();
                    let problems = status.problems.iter().filter(|row| &row.project == target);
                    let name = target_project(model, target)
                        .map(ProjectSnapshot::display_name)
                        .unwrap_or_else(|| client_project_id(target));
                    let reason = blocked_reason(model, target);
                    let retry = weak.clone();
                    let retry_target = target.clone();
                    let try_aria = format!("Try syncing {name} now");
                    v_flex()
                        .id(format!("sync-project-section-{proj_idx}"))
                        .role(Role::Region)
                        .aria_label(name.clone())
                        .gap(px(8.))
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(10.))
                                .child(
                                    accessible_heading(
                                        format!("sync-project-heading-{proj_idx}"),
                                        2,
                                        name.clone(),
                                    )
                                    .flex_1()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(13.)),
                                )
                                .when(count > 0, |row| {
                                    row.child(
                                        accessible_label_node(
                                            format!("sync-project-waiting-{proj_idx}"),
                                            waiting_label(count),
                                        )
                                        .text_color(palette.text_muted)
                                        .text_size(px(12.)),
                                    )
                                    .child({
                                        let cid = client_project_id(target);
                                        action_button_with_selector(
                                            format!("sync-try-{proj_idx}-{cid}"),
                                            format!("sync-try-{cid}"),
                                            "Try now",
                                            try_aria,
                                            true,
                                            palette,
                                            move |_, cx| {
                                                let _ = retry.update(cx, |view, cx| {
                                                    view.try_sync_project(retry_target.clone(), cx)
                                                });
                                            },
                                        )
                                    })
                                }),
                        )
                        .when_some(reason, |section, reason| {
                            section.child(
                                live_status(format!("sync-project-blocked-{proj_idx}"), reason)
                                    .text_color(palette.warning)
                                    .text_size(px(12.)),
                            )
                        })
                        .child(
                            v_flex()
                                .id(format!("sync-project-cards-{proj_idx}"))
                                .role(Role::List)
                                .aria_label(format!("{name} sync items"))
                                .gap(px(8.))
                                .children(problems.map(|problem| {
                                    problem_card(model, problem, pane_size, palette, &weak)
                                }))
                                .children(
                                    waiting
                                        .map(|change| waiting_card(model, change, palette, &weak)),
                                ),
                        )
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

fn task_accessible_label(model: &AppModel, project: &OutboxProject, change: &TaskChange) -> String {
    let task = change.task();
    let key = target_project(model, project)
        .and_then(|p| p.remote.as_ref())
        .map_or_else(
            || task.key.clone(),
            |remote| remote.names.client_key(&task.key).into_owned(),
        );
    if key.number == 0 {
        format!("{} (waiting for a task number)", task.title)
    } else {
        format!("{key} · {}", task.title)
    }
}

fn card(
    card_id: &str,
    palette: &CadetPalette,
    title: String,
    aria_title: &str,
    operation: String,
) -> Stateful<gpui::Div> {
    let summary = format!("{aria_title}, {operation}");
    v_flex()
        .id(format!("sync-card-{card_id}"))
        .role(Role::ListItem)
        .aria_label(summary)
        .gap(px(6.))
        .p(px(12.))
        .rounded(px(7.))
        .border_1()
        .border_color(palette.border_subtle)
        .bg(palette.surface)
        .child(
            div()
                .id(format!("sync-card-title-{card_id}"))
                .role(Role::Heading)
                .aria_level(3)
                .aria_label(aria_title.to_owned())
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(13.))
                .child(title),
        )
        .child(
            accessible_label_node(format!("sync-card-op-{card_id}"), operation)
                .text_size(px(12.))
                .text_color(palette.text_secondary),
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
    let card_id = format!("waiting-{}", change.id.as_str());
    let title = task_label(model, &change.project, &change.change);
    let aria_title = task_accessible_label(model, &change.project, &change.change);
    let take_back_aria = format!("Take back {aria_title}");
    card(
        &card_id,
        palette,
        title,
        &aria_title,
        change_label(&change.change),
    )
    .child(if change.can_take_back {
        h_flex()
            .child(action_with_aria(
                format!("take-back-{}", change.id.as_str()),
                "Take back",
                take_back_aria,
                palette,
                move |window, cx| {
                    let was_control = is_cadet_control_context(window);
                    let _ = weak.update(cx, |view, cx| {
                        view.take_back_sync_change(change.project.clone(), change.id.clone(), cx);
                        if was_control {
                            view.restore_root_focus_after_control(window, cx);
                        }
                    });
                },
            ))
            .into_any_element()
    } else {
        accessible_label_node(
            format!("sync-waiting-sent-{}", change.id.as_str()),
            "This change may already have reached the server.",
        )
        .text_size(px(12.))
        .text_color(palette.text_muted)
        .into_any_element()
    })
    .into_any_element()
}

fn problem_card(
    model: &AppModel,
    problem: &OutboxProblem,
    pane_size: gpui::Size<gpui::Pixels>,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let discard = problem.clone();
    let retry = problem.clone();
    let retry_load_project = problem.project.clone();
    let weak_discard = weak.clone();
    let weak_retry = weak.clone();
    let weak_retry_load = weak.clone();
    let use_mine = problem.retry_action == Some(ProblemResolution::UseMine);
    let comparison_value = model.sync_status.server_values.get(&problem.id);
    let server = comparison_value.and_then(|value| value.as_ref().ok()?.as_ref());
    let server_missing = matches!(comparison_value, Some(Ok(None)));
    let server_error = matches!(comparison_value, Some(Err(_)));
    let can_retry_load = use_mine && (server_error || server_missing);
    let can_drop = !use_mine || server.is_some() || server_missing;
    let drop_label = if use_mine && !server_missing {
        "Keep the server’s"
    } else {
        "Drop"
    };
    let other_version = if !use_mine {
        OtherVersion::NotApplicable
    } else {
        match comparison_value {
            Some(Ok(Some(_))) => OtherVersion::Available,
            None => OtherVersion::Loading("Loading the server’s version…".into()),
            Some(Ok(None)) => {
                OtherVersion::Missing("The server’s version is no longer available.".into())
            }
            Some(Err(err)) => {
                OtherVersion::Error(format!("Could not read the server’s version. {err}"))
            }
        }
    };
    let resolution = problem
        .retry_action
        .filter(|action| *action != ProblemResolution::UseMine || server.is_some());
    let shown = server.cloned().map(Box::new);
    let shown_for_drop = shown.clone();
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
    let available_width = (f32::from(pane_size.width) - 68.0).max(0.0);
    let max_body_height = (f32::from(pane_size.height) - 360.0).clamp(96.0, 320.0);
    let fields = sync_comparison_fields(problem, server);
    let scope = format!("sync-conflict-{}", problem.id.as_str());
    let card_id = format!("problem-{}", problem.id.as_str());
    let title = task_label(model, &problem.project, &problem.change);
    let aria_title = task_accessible_label(model, &problem.project, &problem.change);
    let retry_load_title = aria_title.clone();
    let retry_title = aria_title.clone();
    let drop_title = aria_title.clone();
    let reason_selector = reason.clone();
    card(
        &card_id,
        palette,
        title,
        &aria_title,
        change_label(&problem.change),
    )
    .child(
        live_alert(
            format!("sync-problem-banner-{}", problem.id.as_str()),
            "Could not be saved on the server",
        )
        .text_size(px(12.))
        .text_color(palette.warning),
    )
    .child(
        accessible_label_node(
            format!("sync-problem-reason-{}", problem.id.as_str()),
            reason,
        )
        .debug_selector(move || format!("sync-reason-{reason_selector}"))
        .text_size(px(12.))
        .whitespace_normal()
        .text_color(palette.text_secondary),
    )
    .when(use_mine || problem.change.after().is_some(), |item| {
        item.child(render_comparison(ConflictComparisonProps {
            scope,
            heading_level: 4,
            mine_label: "Yours",
            other_source: OtherSource::Server,
            fields,
            other_version,
            available_width,
            max_body_height,
            palette,
            weak: weak.clone(),
        }))
    })
    .child(
        h_flex()
            .flex_wrap()
            .gap(px(6.))
            .when(can_retry_load, |row| {
                row.child(action_with_aria(
                    format!("sync-conflict-{}-retry-load", problem.id.as_str()),
                    "Retry load",
                    format!("Retry loading server version for {retry_load_title}"),
                    palette,
                    move |window, cx| {
                        let _ = weak_retry_load.update(cx, |view, cx| {
                            view.retry_sync_comparison(retry_load_project.clone(), window, cx);
                        });
                    },
                ))
            })
            .when_some(resolution, |row, resolution| {
                let label = match resolution {
                    ProblemResolution::UseMine if retry.change.after().is_none() => "Delete anyway",
                    ProblemResolution::UseMine => "Use mine",
                    ProblemResolution::CloseAnyway => "Close anyway",
                    _ => "Retry",
                };
                let aria_label = format!("{label} for {retry_title}");
                row.child(action_with_aria(
                    format!("sync-retry-{}", retry.id.as_str()),
                    label,
                    aria_label,
                    palette,
                    move |window, cx| {
                        let was_control = is_cadet_control_context(window);
                        let _ = weak_retry.update(cx, |view, cx| {
                            view.resolve_sync_problem(
                                retry.project.clone(),
                                retry.id.clone(),
                                resolution,
                                shown.clone(),
                                cx,
                            );
                            if was_control {
                                view.restore_root_focus_after_control(window, cx);
                            }
                        });
                    },
                ))
            })
            .child(action_button_with_aria(
                format!("sync-drop-{}", discard.id.as_str()),
                drop_label,
                format!("{drop_label} for {drop_title}"),
                can_drop,
                palette,
                move |window, cx| {
                    let _ = weak_discard.update(cx, |view, cx| {
                        view.confirm_sync_drop(
                            discard.project.clone(),
                            discard.id.clone(),
                            shown_for_drop.clone(),
                            window,
                            cx,
                        );
                    });
                },
            )),
    )
    .into_any_element()
}

fn sync_comparison_fields(issue: &OutboxProblem, server: Option<&Task>) -> Vec<ComparisonField> {
    match (issue.change.before(), issue.change.after()) {
        (Some(_), Some(mine)) => {
            let changed = issue.change.fields();
            let mut ordered = ordered_task_fields(&changed);
            if ordered.is_empty() {
                ordered.push(TaskField::Title);
                if !mine.body.is_empty() || server.is_some_and(|task| !task.body.is_empty()) {
                    ordered.push(TaskField::Description);
                }
            }
            ordered
                .into_iter()
                .map(|field| ComparisonField {
                    label: task_field_label(&field),
                    mine: task_field_content(mine, &field),
                    other: server.map(|task| task_field_content(task, &field)),
                })
                .collect()
        }
        (Some(base), None) => {
            if let Some(current) = server {
                let changed = cadet_core::merge::merge_task(base, current, base).changed;
                let mut ordered = ordered_task_fields(&changed);
                if ordered.is_empty() {
                    ordered.push(TaskField::Title);
                    if !current.body.is_empty() {
                        ordered.push(TaskField::Description);
                    }
                }
                ordered
                    .into_iter()
                    .map(|field| ComparisonField {
                        label: task_field_label(&field),
                        mine: FieldContent::Deleted,
                        other: Some(task_field_content(current, &field)),
                    })
                    .collect()
            } else {
                vec![ComparisonField {
                    label: "Action".into(),
                    mine: FieldContent::Deleted,
                    other: None,
                }]
            }
        }
        (None, Some(mine)) => {
            let mut fields = Vec::new();
            for field in [
                TaskField::Title,
                TaskField::Description,
                TaskField::Due,
                TaskField::Tags,
                TaskField::Prerequisites,
                TaskField::Parent,
            ] {
                let content = task_field_content(mine, &field);
                if content != FieldContent::Empty {
                    fields.push(ComparisonField {
                        label: task_field_label(&field),
                        mine: content,
                        other: None,
                    });
                }
            }
            for name in mine.fields.keys() {
                let field = TaskField::Custom(name.clone());
                let content = task_field_content(mine, &field);
                if content != FieldContent::Empty {
                    fields.push(ComparisonField {
                        label: name.clone(),
                        mine: content,
                        other: None,
                    });
                }
            }
            fields
        }
        (None, None) => Vec::new(),
    }
}

pub(crate) fn action(
    id: impl Into<String>,
    label: &'static str,
    palette: &CadetPalette,
    click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    action_with_aria(id, label, label, palette, click)
}

pub(crate) fn action_with_aria(
    id: impl Into<String>,
    label: &'static str,
    aria_label: impl Into<SharedString>,
    palette: &CadetPalette,
    click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    action_button_with_aria(id, label, aria_label, true, palette, click)
}

fn action_button_with_aria(
    id: impl Into<String>,
    label: &'static str,
    aria_label: impl Into<SharedString>,
    enabled: bool,
    palette: &CadetPalette,
    click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let id = id.into();
    action_button_with_selector(id.clone(), id, label, aria_label, enabled, palette, click)
}

fn action_button_with_selector(
    id: impl Into<String>,
    selector: String,
    label: &'static str,
    aria_label: impl Into<SharedString>,
    enabled: bool,
    palette: &CadetPalette,
    click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let hover = palette.surface_hover;
    accessible_button(
        div().id(id.into()).debug_selector(move || selector),
        aria_label,
        enabled,
        palette,
        click,
    )
    .px(px(8.))
    .py(px(4.))
    .rounded(px(5.))
    .border_1()
    .border_color(palette.border)
    .bg(palette.surface_elevated)
    .text_size(px(12.))
    .when(enabled, |item| item.hover(move |s| s.bg(hover)))
    .when(!enabled, |item| item.opacity(0.45))
    .child(label)
    .into_any_element()
}

pub(crate) fn action_with_focus(
    id: impl Into<String>,
    label: &'static str,
    focus: &FocusHandle,
    palette: &CadetPalette,
    click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let id = id.into();
    accessible_button_with_focus(
        div().id(id.clone()).debug_selector(move || id),
        focus,
        label,
        true,
        palette,
        click,
    )
    .px(px(8.))
    .py(px(4.))
    .rounded(px(5.))
    .border_1()
    .border_color(palette.border)
    .bg(palette.surface_elevated)
    .text_size(px(12.))
    .hover(|item| item.bg(palette.surface_hover))
    .child(label)
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::conflict::{ComparisonSide, version_copy_text};
    use cadet_app::outbox::{EditOptions, Outbox};
    use cadet_core::{Priority, TaskUid};
    use jiff::Timestamp;
    use std::collections::BTreeMap;

    fn sample_task(title: &str, body: &str) -> Task {
        Task {
            uid: TaskUid::generate(),
            key: TaskKey::new("WRK", 1),
            title: title.into(),
            state: "todo".into(),
            created: Timestamp::UNIX_EPOCH,
            updated: Timestamp::UNIX_EPOCH,
            due: None,
            priority: Priority::Normal,
            tags: Vec::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: BTreeMap::new(),
            body: body.into(),
        }
    }

    fn problem_for(change: TaskChange, retry_action: Option<ProblemResolution>) -> OutboxProblem {
        let dir = tempfile::tempdir().unwrap();
        let project = OutboxProject::new("studio", "https://example.test", "work").unwrap();
        let queue = Outbox::open(dir.path()).unwrap();
        let id = queue.enqueue(&project, change.clone()).unwrap();
        OutboxProblem {
            id,
            project,
            change,
            reason: "conflict".into(),
            retry_action,
        }
    }

    #[test]
    fn sync_comparison_fields_handles_edit_delete_and_create_cases() {
        let base = sample_task("Base title", "Base line");
        let mut mine = base.clone();
        mine.body = "Mine line 1\n  Mine line 2".into();
        let mut server = base.clone();
        server.body = "Server line 1\n  Server line 2".into();

        let edit_issue = problem_for(
            TaskChange::edit(base.clone(), mine.clone(), EditOptions::default()),
            Some(ProblemResolution::UseMine),
        );
        let fields = sync_comparison_fields(&edit_issue, Some(&server));
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].label, "Description");
        assert_eq!(
            version_copy_text(&fields, ComparisonSide::Mine).as_deref(),
            Some("Mine line 1\n  Mine line 2")
        );
        assert_eq!(
            version_copy_text(&fields, ComparisonSide::Other).as_deref(),
            Some("Server line 1\n  Server line 2")
        );

        let delete_issue = problem_for(
            TaskChange::delete(base.clone()),
            Some(ProblemResolution::UseMine),
        );
        let delete_fields = sync_comparison_fields(&delete_issue, Some(&server));
        assert_eq!(delete_fields.len(), 1);
        assert_eq!(delete_fields[0].mine, FieldContent::Deleted);
        assert_eq!(
            version_copy_text(&delete_fields, ComparisonSide::Mine),
            None
        );
        assert_eq!(
            version_copy_text(&delete_fields, ComparisonSide::Other).as_deref(),
            Some("Server line 1\n  Server line 2")
        );

        let create_issue = problem_for(TaskChange::create(mine), None);
        let create_fields = sync_comparison_fields(&create_issue, None);
        assert_eq!(create_fields.len(), 2);
        assert_eq!(
            version_copy_text(&create_fields, ComparisonSide::Mine).as_deref(),
            Some("Title: Base title\n\nDescription:\nMine line 1\n  Mine line 2")
        );
    }
}
